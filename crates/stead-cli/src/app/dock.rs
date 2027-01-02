//! Docked questions, approval card keys, and Thread recovery banners above the composer.
//!
//! When the open Thread has an open Question, it docks above the composer and each prompt keeps
//! its own [`Composer`] for its "Other" free-text answer (so the Thread's Draft stays untouched).
//! Otherwise, if the Thread is stopped on `setup_failed`, `waiting_for_reset`, or `interrupted`,
//! the corresponding status banner docks above the composer.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_protocol::Timestamp;
use stead_protocol::layout::TabKind;
use stead_protocol::request::{
    ErrorCode, Outcome, ProfileSwitchTiming, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::thread::{ThreadOptions, UsageLimitResume};
use stead_protocol::thread_log::{
    ApprovalOption, ApprovalOptionId, ApprovalOptionKind, ChoiceId, HarnessRequestId,
    InterruptReason, Item, ItemId, ItemKind, Items, Origin, PromptAnswer, PromptDefault,
    QuestionChoice, QuestionPrompt, ThreadId, TurnOutcome,
};

use super::index::Activity;
use super::popup::{PickerKind, Popup};
use super::{App, Effect, Focus, ThreadStatus, ViewState};
use crate::composer::Composer;
use crate::keymap::{Action, ComposerMode, Context, Preset};
use crate::render::folding::{BlockId, Folds, Level};
use crate::text::{one_line, printable};

/// The message sent when continuing an interrupted Turn from its banner.
const CONTINUE_INTERRUPTED: &str = "Continue where you left off.";

/// The name Steady gives a Worktree setup Terminal's Tab (`worktrees.rs:SETUP_TAB`).
const SETUP_TAB: &str = "setup";

/// Which approval button/key was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalChoice {
    Approve,
    AlwaysAllow,
    Deny,
}

/// An action button on a docked status banner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BannerAction {
    ResumeNow,
    ResumeAtReset,
    SwitchProfile,
    SetupRetry,
    SetupContinue,
    OpenSetupTerminal,
    ContinueInterrupted,
    ApplyProfileSettings,
    CancelProfileSwitch,
}

impl BannerAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ResumeNow => "Resume now",
            Self::ResumeAtReset => "Resume at reset",
            Self::SwitchProfile => "Switch profile",
            Self::SetupRetry => "Retry",
            Self::SetupContinue => "Continue anyway",
            Self::OpenSetupTerminal => "Open setup Terminal",
            Self::ContinueInterrupted => "Continue",
            Self::ApplyProfileSettings => "Apply now",
            Self::CancelProfileSwitch => "Cancel switch",
        }
    }
}

/// Click target inside the dock area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DockHit {
    Choice(usize),
    Back,
    Skip,
    Dismiss,
    Banner(BannerAction),
}

/// Saved state when a single digit temporarily selected a choice in an empty free-text composer,
/// so typing on turns the digit into text (e.g., `"3 retries"`).
#[derive(Clone, Debug)]
struct DigitPending {
    digit: char,
    prev_selected: Vec<ChoiceId>,
    prev_focused: usize,
    prev_show_detail: bool,
}

/// User's work-in-progress answer to one [`QuestionPrompt`].
#[derive(Debug)]
pub(crate) struct PromptDraft {
    pub(crate) selected: Vec<ChoiceId>,
    pub(crate) focused_choice: usize,
    pub(crate) show_detail: bool,
    pub(crate) composer: Composer,
    had_text_default: bool,
    digit_pending: Option<DigitPending>,
    multi_toggled_chain: bool,
    pub(crate) skipped: bool,
}

impl PromptDraft {
    fn from_prompt(prompt: &QuestionPrompt, preset: Preset) -> Self {
        let mut selected = Vec::new();
        let mut focused_choice = 0;
        let mut show_detail = false;
        let mut composer = Composer::new(preset);
        let mut had_text_default = false;

        match &prompt.default {
            Some(PromptDefault::Choices { choices }) => {
                for id in choices {
                    if prompt.choices.iter().any(|c| c.id == *id) && !selected.contains(id) {
                        selected.push(id.clone());
                        if !prompt.multi_select {
                            break;
                        }
                    }
                }
                if let Some(first) = selected.first()
                    && let Some(pos) = prompt.choices.iter().position(|c| c.id == *first)
                {
                    focused_choice = pos;
                    show_detail = true;
                }
            }
            Some(PromptDefault::Text { text }) if prompt.free_text => {
                if let Some(cleaned) = clean_multiline(text) {
                    composer = Composer::with_text(preset, &cleaned);
                    had_text_default = true;
                }
            }
            Some(PromptDefault::Text { .. }) | None => {}
        }

        Self {
            selected,
            focused_choice,
            show_detail,
            composer,
            had_text_default,
            digit_pending: None,
            multi_toggled_chain: false,
            skipped: false,
        }
    }

    /// Selects or toggles choice `idx`, resetting the single-select composer (and its undo/kill
    /// history) so stale text can never override or resurrect alongside the selected choice.
    fn select_choice(&mut self, prompt: &QuestionPrompt, idx: usize, preset: Preset) {
        let choice_id = prompt.choices[idx].id.clone();
        if prompt.multi_select {
            self.toggle_choice(prompt, choice_id);
        } else {
            self.selected = vec![choice_id];
            let was_normal = self.composer.mode() == ComposerMode::Normal;
            self.composer = Composer::new(preset);
            if was_normal {
                self.composer.enter_normal();
            }
        }
        self.focused_choice = idx;
        self.show_detail = true;
        self.skipped = false;
    }

    /// Toggles `choice_id` in `selected`, keeping choices in the prompt's display order.
    fn toggle_choice(&mut self, prompt: &QuestionPrompt, choice_id: ChoiceId) {
        if let Some(pos) = self.selected.iter().position(|id| *id == choice_id) {
            self.selected.remove(pos);
        } else {
            self.selected.push(choice_id);
            self.selected.sort_by_key(|id| {
                prompt
                    .choices
                    .iter()
                    .position(|c| c.id == *id)
                    .unwrap_or(usize::MAX)
            });
        }
    }

    /// Converts a tentatively-selected digit into composer text (and clears single-select choice)
    /// when the user begins typing or pasting free text.
    fn begin_free_text(&mut self, multi_select: bool) {
        if let Some(pending) = self.digit_pending.take() {
            if multi_select {
                self.selected = pending.prev_selected;
                self.focused_choice = pending.prev_focused;
                self.show_detail = pending.prev_show_detail;
            } else {
                self.selected.clear();
                self.show_detail = false;
            }
            let mut buf = [0u8; 4];
            self.composer.insert(pending.digit.encode_utf8(&mut buf));
        } else if !multi_select {
            self.selected.clear();
            self.show_detail = false;
        }
        self.multi_toggled_chain = false;
        self.skipped = false;
    }

    /// The [`PromptAnswer`] this draft currently represents.
    fn to_answer(&self, prompt: &QuestionPrompt) -> PromptAnswer {
        if self.skipped {
            return PromptAnswer {
                prompt_id: prompt.id.clone(),
                choices: Vec::new(),
                other: None,
            };
        }
        let other = if prompt.free_text {
            let text = self.composer.text();
            if !text.trim().is_empty() {
                Some(text.to_owned())
            } else if self.had_text_default && self.selected.is_empty() && prompt.choices.is_empty()
            {
                Some(String::new())
            } else {
                None
            }
        } else {
            None
        };
        let choices = if !prompt.multi_select && other.is_some() {
            Vec::new()
        } else {
            self.selected.clone()
        };
        PromptAnswer {
            prompt_id: prompt.id.clone(),
            choices,
            other,
        }
    }
}

/// Work-in-progress state for one open [`ItemKind::Question`].
#[derive(Debug)]
pub(crate) struct QuestionDraft {
    pub(crate) step: usize,
    pub(crate) prompts: Vec<PromptDraft>,
    pub(crate) error: Option<String>,
    pub(crate) submitting: bool,
}

impl QuestionDraft {
    fn new(prompts: &[QuestionPrompt], preset: Preset) -> Self {
        Self {
            step: 0,
            prompts: prompts
                .iter()
                .map(|p| PromptDraft::from_prompt(p, preset))
                .collect(),
            error: None,
            submitting: false,
        }
    }

    fn current(&self) -> Option<&PromptDraft> {
        self.prompts.get(self.step)
    }

    fn current_mut(&mut self) -> Option<&mut PromptDraft> {
        self.prompts.get_mut(self.step)
    }

    fn set_preset(&mut self, preset: Preset) {
        for prompt in &mut self.prompts {
            prompt.composer.set_preset(preset);
        }
    }
}

/// All dock and request-answering state kept by [`App`].
#[derive(Debug, Default)]
pub(crate) struct DockState {
    questions: BTreeMap<(ThreadId, HarnessRequestId), QuestionDraft>,
    /// Requests already answered/dismissed locally, awaiting `Patch::Resolve` in the log.
    settled: BTreeSet<(ThreadId, HarnessRequestId)>,
    /// Approvals currently in flight to Steady.
    in_flight_approvals: BTreeSet<(ThreadId, HarnessRequestId)>,
    /// Latest error from a banner recovery action, keyed by Thread.
    banner_errors: BTreeMap<ThreadId, String>,
    /// Optimistic `resume_at` timestamp after `ThreadResumeScheduled` arrives before the index
    /// record updates.
    scheduled_resume: BTreeMap<ThreadId, Timestamp>,
}

impl DockState {
    pub(crate) fn set_preset(&mut self, preset: Preset) {
        for draft in self.questions.values_mut() {
            draft.set_preset(preset);
        }
    }

    pub(crate) fn forget_thread(&mut self, thread_id: &ThreadId) {
        self.questions.retain(|(tid, _), _| tid != thread_id);
        self.settled.retain(|(tid, _)| tid != thread_id);
        self.in_flight_approvals.retain(|(tid, _)| tid != thread_id);
        self.banner_errors.remove(thread_id);
        self.scheduled_resume.remove(thread_id);
    }

    pub(crate) fn is_settled(&self, thread_id: &ThreadId, request_id: &HarnessRequestId) -> bool {
        self.settled
            .contains(&(thread_id.clone(), request_id.clone()))
    }
}

/// What currently renders in the dock above the composer.
#[derive(Clone, Debug)]
pub(crate) enum Docked<'a> {
    Question(DockedQuestion<'a>),
    UsageLimit(UsageLimitBanner<'a>),
    SetupFailed(SetupFailedBanner<'a>),
    Interrupted(InterruptedBanner<'a>),
    ProfilePending(ProfilePendingBanner<'a>),
}

/// Snapshot of the docked question for rendering and hit-testing.
#[derive(Clone, Debug)]
pub(crate) struct DockedQuestion<'a> {
    pub(crate) prompt: &'a QuestionPrompt,
    pub(crate) step: usize,
    pub(crate) total: usize,
    pub(crate) selected: Vec<ChoiceId>,
    pub(crate) focused_choice: usize,
    pub(crate) show_detail: bool,
    pub(crate) error: Option<&'a str>,
    pub(crate) submitting: bool,
}

impl DockedQuestion<'_> {
    pub(crate) fn is_last(&self) -> bool {
        self.step + 1 >= self.total
    }

    /// Choice currently expanded in the detail/preview pane, if any.
    pub(crate) fn detail_choice(&self) -> Option<&stead_protocol::thread_log::QuestionChoice> {
        if !self.show_detail {
            return None;
        }
        self.prompt.choices.get(self.focused_choice)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct UsageLimitBanner<'a> {
    pub(crate) resets_at: Option<Timestamp>,
    pub(crate) resume: Option<UsageLimitResume>,
    pub(crate) error: Option<&'a str>,
    pub(crate) pending: ProfilePendingBanner<'a>,
}

impl UsageLimitBanner<'_> {
    pub(crate) fn actions(&self) -> Vec<BannerAction> {
        let mut actions = vec![BannerAction::ResumeNow];
        if self.resets_at.is_some() && self.resume.is_none() {
            actions.push(BannerAction::ResumeAtReset);
        }
        actions.push(BannerAction::SwitchProfile);
        actions.extend(self.pending.actions());
        actions
    }

    /// The reset or retry timestamp rendered in this banner, or `None` when none is shown (such as
    /// after retries are exhausted).
    pub(crate) fn shown_timestamp(&self) -> Option<Timestamp> {
        match self.resume {
            Some(UsageLimitResume::Scheduled { resume_at, .. }) => Some(resume_at),
            Some(UsageLimitResume::Refused) => None,
            None => self.resets_at,
            Some(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SetupFailedBanner<'a> {
    pub(crate) error: Option<&'a str>,
}

impl SetupFailedBanner<'_> {
    pub(crate) fn actions(&self) -> Vec<BannerAction> {
        vec![
            BannerAction::SetupRetry,
            BannerAction::SetupContinue,
            BannerAction::OpenSetupTerminal,
        ]
    }
}

#[derive(Clone, Debug)]
pub(crate) struct InterruptedBanner<'a> {
    pub(crate) reason: Option<InterruptReason>,
    pub(crate) error: Option<&'a str>,
    pub(crate) pending: ProfilePendingBanner<'a>,
}

impl InterruptedBanner<'_> {
    pub(crate) fn actions(&self) -> Vec<BannerAction> {
        let mut actions = vec![BannerAction::ContinueInterrupted];
        actions.extend(self.pending.actions());
        actions
    }
}

/// What of the Harness profile waits for the Thread's Background work. It has a banner of its
/// own, or else a part in the one that shows.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProfilePendingBanner<'a> {
    /// Changed settings of the profile that it runs with.
    pub(crate) settings: bool,
    /// The profile that it switches to.
    pub(crate) switch_to: Option<&'a str>,
}

impl ProfilePendingBanner<'_> {
    /// What another banner says of it.
    pub(crate) fn note(&self) -> Option<&'static str> {
        match (self.settings, self.switch_to) {
            (true, _) => Some("Changed profile settings are waiting."),
            (false, Some(_)) => Some("A profile switch is waiting."),
            (false, None) => None,
        }
    }

    pub(crate) fn actions(&self) -> Vec<BannerAction> {
        let apply = self.settings.then_some(BannerAction::ApplyProfileSettings);
        let cancel = self.switch_to.map(|_| BannerAction::CancelProfileSwitch);
        apply.into_iter().chain(cancel).collect()
    }
}

impl Docked<'_> {
    pub(crate) fn banner_actions(&self) -> Vec<BannerAction> {
        match self {
            Self::Question(_) => Vec::new(),
            Self::UsageLimit(b) => b.actions(),
            Self::SetupFailed(b) => b.actions(),
            Self::Interrupted(b) => b.actions(),
            Self::ProfilePending(b) => b.actions(),
        }
    }
}

/// Cleans an untrusted single-line string from a Harness, treating empty/blank as absent.
pub(crate) fn clean_inline(text: &str) -> Option<String> {
    let cleaned = one_line(text);
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Cleans an untrusted multi-line string from a Harness, treating empty/blank as absent.
pub(crate) fn clean_multiline(text: &str) -> Option<String> {
    let cleaned = printable(text);
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// Sanitized single-line display label for a [`QuestionChoice`], falling back to its cleaned id.
pub(crate) fn choice_label(choice: &QuestionChoice) -> String {
    clean_inline(&choice.label)
        .or_else(|| clean_inline(choice.id.as_str()))
        .unwrap_or_default()
}

/// Live keymap labels for Approve, Always allow, and Deny in the current View.
pub(crate) struct ApprovalKeys {
    pub(crate) approve: Option<String>,
    pub(crate) always_allow: Option<String>,
    pub(crate) deny: Option<String>,
}

/// The keymap context of the underlying Thread region, even while a popup (such as `F1` help)
/// temporarily sets `view.context` to `Context::Popup`.
pub(crate) fn thread_context(view: &ViewState<'_>) -> Context {
    if let Some(Popup::Help { of, .. }) = view.popup {
        return *of;
    }
    match view.focus {
        Focus::Conversation => Context::Conversation,
        Focus::Pending => Context::Pending,
        Focus::Composer => Context::Composer(match view.loaded.keymap.preset() {
            Preset::Emacs => ComposerMode::Emacs,
            Preset::Vim => view.composer.mode(),
        }),
        _ => view.context,
    }
}

/// Whether the literal default Conversation key (`y`, `Y`, `n`) still maps to its preset
/// Conversation action (`CopyItem`, `CopyThreadId`, `FindNext`), so it hasn't been rebound to
/// `none` or another action.
fn conversation_default_key_intact(
    keymap: &crate::keymap::Keymap,
    key: KeyEvent,
    default_action: Action,
) -> bool {
    matches!(
        keymap.resolve(
            &mut crate::keymap::Pending::default(),
            Context::Conversation,
            key,
        ),
        crate::keymap::Resolution::Action(a) if a == default_action
    )
}

/// Resolves an approval action's active key in Conversation: an explicit Conversation/Global
/// binding first, else the default `y`/`Y`/`n` shortcut if still bound to its preset Conversation
/// action.
fn conversation_approval_key(
    keymap: &crate::keymap::Keymap,
    action: Action,
    default_key: char,
    default_conv: Action,
) -> Option<String> {
    keymap.key_for(Context::Conversation, action).or_else(|| {
        let ev = KeyEvent::new(KeyCode::Char(default_key), KeyModifiers::NONE);
        conversation_default_key_intact(keymap, ev, default_conv).then(|| default_key.to_string())
    })
}

/// Where a fallback approval key works when it isn't active directly in the queried context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalFallback {
    NormalOrConversation,
    Normal,
    Conversation,
}

impl ApprovalFallback {
    fn label(self) -> &'static str {
        match self {
            Self::NormalOrConversation => "NORMAL or conversation",
            Self::Normal => "NORMAL",
            Self::Conversation => "conversation",
        }
    }
}

/// One resolved approval key, together with whether it only works via fallback to another context.
struct ResolvedApprovalKey {
    key: String,
    fallback: Option<ApprovalFallback>,
}

/// Resolves one approval action's key in `context`, recording whether it comes from a fallback
/// context (NORMAL or Conversation) rather than a direct binding in `context` or Global.
/// When `allow_other_fallback` is true (used for visible approval card footers), non-Thread
/// contexts like Sidebar/Diff/Terminal fall back to Conversation; when false (used for `F1` help),
/// those contexts only report approval actions directly bound in `context` or Global.
fn resolve_approval_key(
    keymap: &crate::keymap::Keymap,
    context: Context,
    action: Action,
    default_key: char,
    default_conv: Action,
    allow_other_fallback: bool,
) -> Option<ResolvedApprovalKey> {
    match context {
        Context::Composer(ComposerMode::Normal) | Context::Pending => keymap
            .key_for(context, action)
            .map(|key| ResolvedApprovalKey {
                key,
                fallback: None,
            }),
        Context::Conversation => {
            conversation_approval_key(keymap, action, default_key, default_conv).map(|key| {
                ResolvedApprovalKey {
                    key,
                    fallback: None,
                }
            })
        }
        Context::Composer(ComposerMode::Insert) => {
            if let Some(key) = keymap.key_for(context, action) {
                return Some(ResolvedApprovalKey {
                    key,
                    fallback: None,
                });
            }
            let normal = keymap.key_for(Context::Composer(ComposerMode::Normal), action);
            let conv = conversation_approval_key(keymap, action, default_key, default_conv);
            if let Some(key) = normal {
                let fallback = if conv.as_deref() == Some(key.as_str()) {
                    ApprovalFallback::NormalOrConversation
                } else {
                    ApprovalFallback::Normal
                };
                Some(ResolvedApprovalKey {
                    key,
                    fallback: Some(fallback),
                })
            } else {
                conv.map(|key| ResolvedApprovalKey {
                    key,
                    fallback: Some(ApprovalFallback::Conversation),
                })
            }
        }
        Context::Composer(ComposerMode::Emacs) => {
            if let Some(key) = keymap.key_for(context, action) {
                return Some(ResolvedApprovalKey {
                    key,
                    fallback: None,
                });
            }
            conversation_approval_key(keymap, action, default_key, default_conv).map(|key| {
                ResolvedApprovalKey {
                    key,
                    fallback: Some(ApprovalFallback::Conversation),
                }
            })
        }
        _ => {
            if let Some(key) = keymap.key_for(context, action) {
                return Some(ResolvedApprovalKey {
                    key,
                    fallback: None,
                });
            }
            allow_other_fallback
                .then(|| conversation_approval_key(keymap, action, default_key, default_conv))
                .flatten()
                .map(|key| ResolvedApprovalKey {
                    key,
                    fallback: Some(ApprovalFallback::Conversation),
                })
        }
    }
}

/// Whether `A-Left` is unbound in `context` (so the docked question can use it to step back
/// without shadowing a user's explicit keymap binding).
fn is_alt_left_unbound(keymap: &crate::keymap::Keymap, context: Context) -> bool {
    matches!(
        keymap.resolve(
            &mut crate::keymap::Pending::default(),
            context,
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
        ),
        crate::keymap::Resolution::PassThrough { .. }
    )
}

/// Resolves the live keys that trigger approval actions for `view`.
pub(crate) fn approval_keys(view: &ViewState<'_>) -> ApprovalKeys {
    let keymap = &view.loaded.keymap;
    let context = thread_context(view);
    let lookup = |action: Action, default_key: char, default_conv: Action| {
        resolve_approval_key(keymap, context, action, default_key, default_conv, true)
            .map(|resolved| resolved.key)
    };
    ApprovalKeys {
        approve: lookup(Action::Approve, 'y', Action::CopyItem),
        always_allow: lookup(Action::AlwaysAllow, 'Y', Action::CopyThreadId),
        deny: lookup(Action::Deny, 'n', Action::FindNext),
    }
}

/// Whether `item` is an open, unanswered, live, non-rewound approval request.
fn is_open_approval(item: &Item, dock: &DockState, thread_id: &ThreadId) -> bool {
    match &item.kind {
        ItemKind::ApprovalRequest { request_id, .. } => {
            item.origin == Origin::Live
                && item.rewound_by.is_none()
                && item.resolution.is_none()
                && !dock.is_settled(thread_id, request_id)
        }
        _ => false,
    }
}

/// Whether `item` is an open, unanswered, live, non-rewound question with at least one prompt.
fn is_open_question(item: &Item, dock: &DockState, thread_id: &ThreadId) -> bool {
    match &item.kind {
        ItemKind::Question {
            request_id,
            prompts,
            ..
        } => {
            item.origin == Origin::Live
                && item.rewound_by.is_none()
                && item.resolution.is_none()
                && !prompts.is_empty()
                && !dock.is_settled(thread_id, request_id)
        }
        _ => false,
    }
}

/// Picks the option id matching `choice` for an approval request, if offered.
pub(crate) fn approval_option_id(
    options: &[ApprovalOption],
    can_always_allow: bool,
    choice: ApprovalChoice,
) -> Option<ApprovalOptionId> {
    if !options.is_empty() {
        let opt = match choice {
            ApprovalChoice::Approve => options
                .iter()
                .find(|o| o.kind == ApprovalOptionKind::AllowOnce),
            ApprovalChoice::AlwaysAllow => options
                .iter()
                .find(|o| o.kind == ApprovalOptionKind::AllowAlways),
            ApprovalChoice::Deny => options
                .iter()
                .find(|o| o.kind == ApprovalOptionKind::DenyOnce)
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.kind == ApprovalOptionKind::DenyAlways)
                }),
        };
        return opt.map(|o| o.id.clone());
    }
    // Minimal or legacy approval items without explicit options.
    match choice {
        ApprovalChoice::Approve => Some(ApprovalOptionId::new("allow")),
        ApprovalChoice::AlwaysAllow => {
            can_always_allow.then(|| ApprovalOptionId::new("allow_always"))
        }
        ApprovalChoice::Deny => Some(ApprovalOptionId::new("deny")),
    }
}

/// Whether an approval offers `AlwaysAllow`.
pub(crate) fn approval_offers_always(options: &[ApprovalOption], can_always_allow: bool) -> bool {
    approval_option_id(options, can_always_allow, ApprovalChoice::AlwaysAllow).is_some()
}

/// Shared lookup for the open question item that should dock above the composer.
/// Must not call `App::view()` so `App::shown_composer()` can query it without re-entering.
fn find_open_question<'a>(
    thread_id: &ThreadId,
    items: &'a Items,
    folds: &Folds,
    dock: &DockState,
) -> Option<&'a Item> {
    if let Some(BlockId {
        level: Level::Item,
        item,
    }) = &folds.cursor
        && let Some(focused) = items.get(item)
        && is_open_question(focused, dock, thread_id)
    {
        return Some(focused);
    }
    let open = || {
        items
            .as_slice()
            .iter()
            .filter(|item| is_open_question(item, dock, thread_id))
    };
    open()
        .find(|item| matches!(item.kind, ItemKind::Question { blocking: true, .. }))
        .or_else(|| open().next())
}

impl<'a> ViewState<'a> {
    /// The open question item that should dock above the composer, if any.
    fn open_question_item(&self) -> Option<&'a Item> {
        let thread_id = self.open_thread()?;
        if self.open_subagent().is_some() {
            return None;
        }
        find_open_question(thread_id, self.items, self.folds, self.dock)
    }

    /// What currently docks above the composer (a Question or a status banner), if anything.
    pub(crate) fn dock(&self) -> Option<Docked<'a>> {
        let thread_id = self.open_thread()?;
        if self.open_subagent().is_some() {
            return None;
        }
        if let Some(item) = self.open_question_item()
            && let ItemKind::Question {
                request_id,
                prompts,
                ..
            } = &item.kind
        {
            let draft = self
                .dock
                .questions
                .get(&(thread_id.clone(), request_id.clone()));
            let step = draft
                .map(|d| d.step.min(prompts.len().saturating_sub(1)))
                .unwrap_or(0);
            let prompt = &prompts[step];
            let (selected, focused_choice, show_detail) =
                match draft.and_then(|d| d.prompts.get(step)) {
                    Some(pd) => (pd.selected.clone(), pd.focused_choice, pd.show_detail),
                    None => {
                        let temp = PromptDraft::from_prompt(prompt, self.loaded.keymap.preset());
                        (temp.selected, temp.focused_choice, temp.show_detail)
                    }
                };
            return Some(Docked::Question(DockedQuestion {
                prompt,
                step,
                total: prompts.len(),
                selected,
                focused_choice,
                show_detail,
                error: draft.and_then(|d| d.error.as_deref()),
                submitting: draft.is_some_and(|d| d.submitting),
            }));
        }

        let record = self.index.thread(thread_id)?;
        let error = self.dock.banner_errors.get(thread_id).map(String::as_str);
        let pending = ProfilePendingBanner {
            settings: record.pending_profile_settings,
            switch_to: record.pending_profile_switch.as_deref(),
        };
        match record.state {
            Activity::SetupFailed => Some(Docked::SetupFailed(SetupFailedBanner { error })),
            Activity::WaitingForReset => {
                let resume = record.usage_limit_resume.clone().or_else(|| {
                    self.dock.scheduled_resume.get(thread_id).map(|&resume_at| {
                        UsageLimitResume::Scheduled {
                            resume_at,
                            retry: 0,
                        }
                    })
                });
                Some(Docked::UsageLimit(UsageLimitBanner {
                    resets_at: record.resets_at,
                    resume,
                    error,
                    pending,
                }))
            }
            Activity::Interrupted if self.status == ThreadStatus::Idle => {
                let reason = self.items.as_slice().iter().rev().find_map(|item| {
                    if item.scope.is_some() || item.rewound_by.is_some() {
                        return None;
                    }
                    match item.kind {
                        ItemKind::TurnFinished {
                            outcome: TurnOutcome::Interrupted { reason },
                        } => Some(reason),
                        _ => None,
                    }
                });
                Some(Docked::Interrupted(InterruptedBanner {
                    reason,
                    error,
                    pending,
                }))
            }
            _ => {
                let waits = !pending.actions().is_empty();
                waits.then_some(Docked::ProfilePending(pending))
            }
        }
    }

    /// The docked question snapshot, if a question is currently docked.
    pub(crate) fn docked_question(&self) -> Option<DockedQuestion<'a>> {
        match self.dock()? {
            Docked::Question(q) => Some(q),
            _ => None,
        }
    }

    /// Whether the composer is currently editing a docked question's "Other" answer.
    pub(crate) fn is_answering_question(&self) -> bool {
        !self.is_editing_pending() && self.docked_question().is_some()
    }

    /// Whether the docked question's composer is locked against editing (choices-only or
    /// submitting).
    pub(crate) fn is_question_locked(&self) -> bool {
        !self.is_editing_pending()
            && self
                .docked_question()
                .is_some_and(|q| !q.prompt.free_text || q.submitting)
    }

    /// Whether `item` is currently an open, answerable approval in this Thread.
    pub(crate) fn is_open_approval(&self, item: &Item) -> bool {
        self.open_thread()
            .is_some_and(|thread_id| is_open_approval(item, self.dock, thread_id))
    }

    /// The oldest open approval card in this View.
    pub(crate) fn oldest_open_approval(&self) -> Option<&'a Item> {
        let thread_id = self.open_thread()?;
        self.view_items()
            .find(|item| is_open_approval(item, self.dock, thread_id))
    }

    /// Whether an approval card is currently open in this View.
    pub(crate) fn has_open_approval(&self) -> bool {
        self.oldest_open_approval().is_some()
    }

    /// Formats a future/reset timestamp in the client's time zone, with relative countdown when
    /// `self.now` is known.
    pub(crate) fn format_reset_time(&self, ts: Timestamp) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let tz = jiff::tz::TimeZone::get(self.time_zone()).unwrap_or(jiff::tz::TimeZone::UTC);
        let clock = jiff::Timestamp::from_millisecond(ts.unix_millis())
            .ok()
            .map(|jt| {
                let dt = tz.to_datetime(jt);
                let same_day = self
                    .now
                    .and_then(|now| jiff::Timestamp::from_millisecond(now.unix_millis()).ok())
                    .is_some_and(|now| tz.to_datetime(now).date() == dt.date());
                if same_day {
                    format!("{:02}:{:02}", dt.hour(), dt.minute())
                } else {
                    let month = MONTHS
                        .get(usize::from(dt.month().unsigned_abs().saturating_sub(1)))
                        .copied()
                        .unwrap_or("???");
                    format!(
                        "{month} {:02} {:02}:{:02}",
                        dt.day(),
                        dt.hour(),
                        dt.minute()
                    )
                }
            })
            .unwrap_or_else(|| ts.to_string());
        if let Some(now) = self.now {
            let diff_ms = ts.unix_millis() - now.unix_millis();
            if diff_ms > 0 {
                return format!("{clock} (in {})", crate::text::duration(diff_ms));
            }
        }
        clock
    }
}

/// Whether `body` is a dock or approval request handled by [`App::dock_answered`].
pub(super) fn is_request(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::QuestionAnswer { .. }
            | RequestBody::QuestionDismiss { .. }
            | RequestBody::ApprovalAnswer { .. }
            | RequestBody::ThreadResumeNow { .. }
            | RequestBody::ThreadResumeAtReset { .. }
            | RequestBody::ThreadSetupRetry { .. }
            | RequestBody::ThreadSetupContinue { .. }
            | RequestBody::ThreadSetOptions { .. }
    )
}

impl App {
    /// Active `(ThreadId, HarnessRequestId)` and prompt list for the currently docked question,
    /// read directly from `self.thread` so it never re-enters `App::view()`.
    fn active_question(&self) -> Option<(&ThreadId, &HarnessRequestId, &[QuestionPrompt])> {
        let thread = self.thread.as_ref()?;
        if !thread.subagents.is_empty() {
            return None;
        }
        let item = find_open_question(
            &thread.id,
            &thread.items,
            &thread.reading().folds,
            &self.dock,
        )?;
        match &item.kind {
            ItemKind::Question {
                request_id,
                prompts,
                ..
            } => Some((&thread.id, request_id, prompts)),
            _ => None,
        }
    }

    /// Active `(ThreadId, HarnessRequestId)` for the currently docked question, if any.
    fn active_question_key(&self) -> Option<(ThreadId, HarnessRequestId)> {
        let (thread_id, request_id, _) = self.active_question()?;
        Some((thread_id.clone(), request_id.clone()))
    }

    /// Whether a docked question currently owns the composer (and we aren't editing a Pending
    /// message or viewing a Subagent).
    pub(super) fn is_answering_question(&self) -> bool {
        self.subagent_views() == 0 && !self.is_editing_pending() && self.active_question().is_some()
    }

    /// Whether the user can act on the docked question right now (on the conversation Tab, with
    /// focus on the composer or conversation).
    fn can_act_on_question(&self) -> bool {
        self.tab_id().is_none()
            && matches!(self.focus, Focus::Composer | Focus::Conversation)
            && self.is_answering_question()
    }

    /// Active question key, step index, total prompt count, and cloned prompt without rebuilding
    /// [`ViewState`].
    fn active_question_step(
        &self,
    ) -> Option<(ThreadId, HarnessRequestId, usize, usize, QuestionPrompt)> {
        let (thread_id, request_id, prompts) = self.active_question()?;
        let key = (thread_id.clone(), request_id.clone());
        let total = prompts.len();
        let step = self
            .dock
            .questions
            .get(&key)
            .map(|d| d.step.min(total.saturating_sub(1)))
            .unwrap_or(0);
        let prompt = prompts.get(step)?.clone();
        Some((key.0, key.1, step, total, prompt))
    }

    /// Whether the currently docked question's active prompt allows free text.
    pub(super) fn question_allows_free_text(&self) -> bool {
        self.active_question_step()
            .is_some_and(|(_, _, _, _, p)| p.free_text)
    }

    /// Whether the currently docked question has an answer or dismiss request in flight.
    pub(super) fn is_question_submitting(&self) -> bool {
        self.active_question_key()
            .and_then(|key| self.dock.questions.get(&key))
            .is_some_and(|draft| draft.submitting)
    }

    /// Whether the docked question's composer refuses edits right now (choices-only or submitting).
    pub(super) fn is_question_composer_locked(&self) -> bool {
        self.is_answering_question()
            && (!self.question_allows_free_text() || self.is_question_submitting())
    }

    /// Keeps single-select choice state consistent after `write_key` edits a question composer
    /// (for example via Vim `u` or Emacs `C-y`).
    pub(super) fn after_question_composer_edit(&mut self) {
        if !self.is_answering_question() {
            return;
        }
        let Some((thread_id, request_id, step, _, prompt)) = self.active_question_step() else {
            return;
        };
        if prompt.multi_select {
            return;
        }
        if let Some(draft) = self.dock.questions.get_mut(&(thread_id, request_id))
            && let Some(pd) = draft.prompts.get_mut(step)
            && !pd.composer.text().is_empty()
        {
            pd.selected.clear();
            pd.show_detail = false;
            pd.skipped = false;
        }
    }

    /// The current docked question prompt's composer, if a question is docked.
    pub(super) fn question_composer(&self) -> Option<&Composer> {
        let key = self.active_question_key()?;
        self.dock
            .questions
            .get(&key)?
            .current()
            .map(|p| &p.composer)
    }

    /// Mutable reference to the current docked question prompt's composer, if a question is docked.
    pub(super) fn question_composer_mut(&mut self) -> Option<&mut Composer> {
        let key = self.active_question_key()?;
        self.dock
            .questions
            .get_mut(&key)?
            .current_mut()
            .map(|p| &mut p.composer)
    }

    /// Reconciles dock drafts with the open Thread's log and index state.
    pub(super) fn sync_dock(&mut self) {
        let Some(thread) = &self.thread else {
            return;
        };
        let thread_id = thread.id.clone();
        let preset = self.loaded.keymap.preset();

        // Collect all currently open questions in this Thread.
        let mut open_ids: BTreeSet<HarnessRequestId> = BTreeSet::new();
        let mut to_init: Vec<(HarnessRequestId, Vec<QuestionPrompt>)> = Vec::new();
        for item in thread.items.as_slice() {
            if is_open_question(item, &self.dock, &thread_id)
                && let ItemKind::Question {
                    request_id,
                    prompts,
                    ..
                } = &item.kind
            {
                open_ids.insert(request_id.clone());
                let key = (thread_id.clone(), request_id.clone());
                if !self.dock.questions.contains_key(&key) {
                    to_init.push((request_id.clone(), prompts.clone()));
                }
            }
        }
        for (request_id, prompts) in to_init {
            let mut draft = QuestionDraft::new(&prompts, preset);
            let known = self.compute_known_chips_for(&thread_id, true);
            for pd in &mut draft.prompts {
                pd.composer.recognize_chips(&known, false);
            }
            self.dock
                .questions
                .insert((thread_id.clone(), request_id), draft);
        }

        // Remove question drafts that are resolved/rewound (or absent once full log is loaded).
        let fully_loaded = thread.loaded && !thread.older.possible;
        let items = &thread.items;
        self.dock.questions.retain(|(tid, req_id), _| {
            if *tid != thread_id {
                return true;
            }
            if open_ids.contains(req_id) {
                return true;
            }
            if fully_loaded {
                return false;
            }
            // Keep only if not yet present in loaded items (might live in unloaded older page).
            !items.as_slice().iter().any(|item| {
                matches!(&item.kind, ItemKind::Question { request_id, .. } if request_id == req_id)
            })
        });

        // Clean settled entries only once this Thread's log has loaded, keeping entries whose
        // items may live in unloaded older pages.
        if thread.loaded {
            let mut still_open_in_log: BTreeSet<HarnessRequestId> = BTreeSet::new();
            for item in items.as_slice() {
                if item.resolution.is_none() && item.rewound_by.is_none() {
                    match &item.kind {
                        ItemKind::ApprovalRequest { request_id, .. }
                        | ItemKind::Question { request_id, .. } => {
                            still_open_in_log.insert(request_id.clone());
                        }
                        _ => {}
                    }
                }
            }
            self.dock.settled.retain(|(tid, req_id)| {
                if *tid != thread_id {
                    return true;
                }
                if still_open_in_log.contains(req_id) {
                    return true;
                }
                if fully_loaded {
                    return false;
                }
                !items.as_slice().iter().any(|item| {
                    matches!(
                        &item.kind,
                        ItemKind::ApprovalRequest { request_id, .. }
                            | ItemKind::Question { request_id, .. }
                        if request_id == req_id
                    )
                })
            });
        }

        // Clear optimistic scheduled resume or stale banner errors once the record catches up.
        if let Some(record) = self.index.thread(&thread_id) {
            if record.state != Activity::WaitingForReset || record.usage_limit_resume.is_some() {
                self.dock.scheduled_resume.remove(&thread_id);
            }
            if !matches!(
                record.state,
                Activity::WaitingForReset | Activity::SetupFailed | Activity::Interrupted
            ) {
                self.dock.banner_errors.remove(&thread_id);
            }
        }
    }

    /// Handles dock-specific keys and Conversation approval shortcuts before keymap resolution.
    pub(super) fn handle_dock_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        if self.popup.is_some()
            || self.pending != crate::keymap::Pending::default()
            || self.is_covered()
            || self.copying.is_some()
            || self.resizing
            || self.is_typing_find()
            || self.page_state.is_searching
            || self.tab_id().is_some()
        {
            return None;
        }
        let key = crate::keymap::canonical(key);
        // In Conversation focus (including Subagent Views), handle default `y`/`Y`/`n` approval
        // shortcuts directly when the user has not explicitly bound `Approve`/`AlwaysAllow`/`Deny`
        // in Conversation, avoiding hijacking remapped `CopyItem`/`CopyThreadId`/`FindNext`.
        if let Some(effects) = self.handle_conversation_approval_key(key) {
            return Some(effects);
        }
        if self.is_editing_pending() || self.subagent_views() > 0 {
            return None;
        }
        enum Kind {
            Question,
            Banner(Vec<BannerAction>),
        }
        let kind = match self.view().dock()? {
            Docked::Question(_) => Kind::Question,
            docked => Kind::Banner(docked.banner_actions()),
        };
        match kind {
            Kind::Question => self.handle_question_key(key),
            Kind::Banner(actions) => self.handle_banner_key(&actions, key),
        }
    }

    fn handle_conversation_approval_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        if self.focus != Focus::Conversation || !self.view().has_open_approval() {
            return None;
        }
        let (action, default_conv, choice) = match (key.code, key.modifiers) {
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                (Action::Approve, Action::CopyItem, ApprovalChoice::Approve)
            }
            (KeyCode::Char('Y'), KeyModifiers::NONE) => (
                Action::AlwaysAllow,
                Action::CopyThreadId,
                ApprovalChoice::AlwaysAllow,
            ),
            (KeyCode::Char('n'), KeyModifiers::NONE) => {
                if self.view().find.is_some() && !self.cursor_is_on_open_approval() {
                    return None;
                }
                (Action::Deny, Action::FindNext, ApprovalChoice::Deny)
            }
            _ => return None,
        };
        // Only intercept default `y`/`Y`/`n` when the user has neither explicitly bound this
        // approval action in Conversation/Global nor rebound `y`/`Y`/`n` away from its preset
        // Conversation action.
        if self
            .loaded
            .keymap
            .key_for(Context::Conversation, action)
            .is_some()
            || !conversation_default_key_intact(&self.loaded.keymap, key, default_conv)
        {
            return None;
        }
        Some(self.answer_approval(choice))
    }

    fn handle_question_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        if !matches!(self.focus, Focus::Composer | Focus::Conversation) {
            return None;
        }
        let (thread_id, request_id, step, _, prompt) = self.active_question_step()?;
        let is_in_composer = self.focus == Focus::Composer;
        let preset = self.loaded.keymap.preset();
        let context = self.context();
        let in_writing = is_in_composer && self.shown_composer().mode() != ComposerMode::Normal;
        let has_choices = !prompt.choices.is_empty();

        // Ensure draft exists before mutating.
        let key_pair = (thread_id, request_id);
        let draft = self.dock.questions.get_mut(&key_pair)?;
        if draft.submitting {
            return (in_writing
                && matches!(
                    (key.code, key.modifiers),
                    (
                        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete,
                        KeyModifiers::NONE | KeyModifiers::SHIFT
                    )
                ))
            .then(Vec::new);
        }
        let pd = draft.prompts.get_mut(step)?;
        let is_empty = pd.composer.text().is_empty();

        // 0. `A-Left` steps back only when `step > 0` (and never steals Meta-Left word movement in
        //    Emacs composer, explicit keymap bindings, or when no prior question step exists).
        if step > 0
            && (key.code, key.modifiers) == (KeyCode::Left, KeyModifiers::ALT)
            && !(is_in_composer && preset == Preset::Emacs)
            && is_alt_left_unbound(&self.loaded.keymap, context)
        {
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            draft.step -= 1;
            return Some(Vec::new());
        }

        // 1. Digit 1..=9 selects/toggles a choice when composer is empty, in Conversation/NORMAL,
        //    or when free text is disallowed.
        if let (KeyCode::Char(ch @ '1'..='9'), KeyModifiers::NONE) = (key.code, key.modifiers) {
            let idx = (ch as usize) - ('1' as usize);
            if idx < prompt.choices.len() && (!in_writing || is_empty || !prompt.free_text) {
                let prev_selected = pd.selected.clone();
                let prev_focused = pd.focused_choice;
                let prev_show_detail = pd.show_detail;

                pd.select_choice(&prompt, idx, preset);

                if in_writing && prompt.free_text && is_empty {
                    if prompt.multi_select {
                        if pd.digit_pending.is_none() && !pd.multi_toggled_chain {
                            pd.digit_pending = Some(DigitPending {
                                digit: ch,
                                prev_selected,
                                prev_focused,
                                prev_show_detail,
                            });
                        } else {
                            pd.digit_pending = None;
                            pd.multi_toggled_chain = !pd.selected.is_empty();
                        }
                    } else {
                        let (base_selected, base_focused, base_show) = match pd.digit_pending.take()
                        {
                            Some(prev) => {
                                (prev.prev_selected, prev.prev_focused, prev.prev_show_detail)
                            }
                            None => (prev_selected, prev_focused, prev_show_detail),
                        };
                        pd.digit_pending = Some(DigitPending {
                            digit: ch,
                            prev_selected: base_selected,
                            prev_focused: base_focused,
                            prev_show_detail: base_show,
                        });
                    }
                } else {
                    pd.digit_pending = None;
                    pd.multi_toggled_chain = false;
                }
                return Some(Vec::new());
            }
        }

        // 2. Backspace right after a pending digit reverts the choice selection.
        if in_writing
            && prompt.free_text
            && is_empty
            && (key.code, key.modifiers) == (KeyCode::Backspace, KeyModifiers::NONE)
            && let Some(pending) = pd.digit_pending.take()
        {
            pd.selected = pending.prev_selected;
            pd.focused_choice = pending.prev_focused;
            pd.show_detail = pending.prev_show_detail;
            pd.multi_toggled_chain = false;
            return Some(Vec::new());
        }

        // 3. Typing any other printable character after a digit in INSERT/EMACS turns the digit
        //    into text (e.g., "3 retries" or "30").
        if in_writing
            && prompt.free_text
            && matches!(
                (key.code, key.modifiers),
                (KeyCode::Char(_), KeyModifiers::NONE | KeyModifiers::SHIFT)
            )
        {
            pd.begin_free_text(prompt.multi_select);
            return None;
        }

        // 4. Space toggles the focused choice in multi-select when not typing free text.
        if (key.code, key.modifiers) == (KeyCode::Char(' '), KeyModifiers::NONE)
            && prompt.multi_select
            && has_choices
            && (!in_writing || !prompt.free_text)
        {
            let idx = pd.focused_choice.min(prompt.choices.len() - 1);
            let choice_id = prompt.choices[idx].id.clone();
            pd.toggle_choice(&prompt, choice_id);
            pd.show_detail = true;
            pd.skipped = false;
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            return Some(Vec::new());
        }

        // 5. Up/Down navigates choices in the dock when composer is empty or choices-only.
        if is_in_composer
            && has_choices
            && (is_empty || !prompt.free_text)
            && matches!(
                (key.code, key.modifiers),
                (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE)
            )
        {
            let len = prompt.choices.len();
            let next = if !pd.show_detail {
                if key.code == KeyCode::Up { len - 1 } else { 0 }
            } else if key.code == KeyCode::Up {
                pd.focused_choice.checked_sub(1).unwrap_or(len - 1)
            } else {
                (pd.focused_choice + 1) % len
            };
            pd.focused_choice = next;
            pd.show_detail = true;
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            if !prompt.multi_select {
                pd.selected = vec![prompt.choices[next].id.clone()];
                pd.skipped = false;
            }
            return Some(Vec::new());
        }

        // 6. Left goes back to the previous prompt when composer is empty or choices-only.
        if is_in_composer
            && step > 0
            && (is_empty || !prompt.free_text)
            && (key.code, key.modifiers) == (KeyCode::Left, KeyModifiers::NONE)
        {
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            draft.step -= 1;
            return Some(Vec::new());
        }

        // 7. Block plain text input in choices-only prompts while focused in the composer.
        if in_writing
            && !prompt.free_text
            && matches!(
                (key.code, key.modifiers),
                (
                    KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete,
                    KeyModifiers::NONE | KeyModifiers::SHIFT
                )
            )
        {
            pd.digit_pending = None;
            return Some(Vec::new());
        }

        // Any other key (Esc, Enter, arrows, chords) settles pending digit state.
        pd.digit_pending = None;
        pd.multi_toggled_chain = false;
        None
    }

    fn handle_banner_key(
        &mut self,
        actions: &[BannerAction],
        key: KeyEvent,
    ) -> Option<Vec<Effect>> {
        let can_act = self.focus == Focus::Conversation
            || (self.focus == Focus::Composer
                && self.shown_composer().mode() == ComposerMode::Normal);
        if !can_act {
            return None;
        }
        let (KeyCode::Char(ch @ '1'..='9'), KeyModifiers::NONE) = (key.code, key.modifiers) else {
            return None;
        };
        let idx = (ch as usize) - ('1' as usize);
        let action = actions.get(idx).copied()?;
        Some(self.run_banner_action(action))
    }

    /// Pastes text into the docked question's "Other" composer, if allowed.
    /// Returns `true` if handled (including blocked on a choices-only or submitting prompt).
    pub(super) fn paste_in_question(&mut self, text: &str) -> bool {
        if self.tab_id().is_some() || !self.is_answering_question() {
            return false;
        }
        if !matches!(self.focus, Focus::Composer | Focus::Conversation) && self.copying.is_none() {
            return false;
        }
        let Some((thread_id, request_id, step, _, prompt)) = self.active_question_step() else {
            return false;
        };
        if !prompt.free_text {
            self.inform("This question only accepts the listed choices".to_owned());
            return true;
        }
        if let Some(draft) = self.dock.questions.get_mut(&(thread_id, request_id)) {
            if draft.submitting {
                return true;
            }
            if let Some(pd) = draft.prompts.get_mut(step) {
                pd.begin_free_text(prompt.multi_select);
                pd.composer.paste(text);
            }
        }
        if self.focus == Focus::Conversation && self.copying.is_none() {
            self.set_focus(Focus::Composer);
        }
        true
    }

    /// Handles `Action::PreviousQuestion`.
    pub(super) fn question_back(&mut self) {
        if !self.can_act_on_question() {
            return;
        }
        let Some(key) = self.active_question_key() else {
            return;
        };
        if let Some(draft) = self.dock.questions.get_mut(&key)
            && draft.step > 0
            && !draft.submitting
        {
            if let Some(pd) = draft.current_mut() {
                pd.digit_pending = None;
                pd.multi_toggled_chain = false;
            }
            draft.step -= 1;
        }
    }

    /// Handles `Action::SkipQuestion`.
    pub(super) fn skip_question(&mut self) -> Vec<Effect> {
        if !self.can_act_on_question() {
            return Vec::new();
        }
        let Some((thread_id, request_id, step, total, prompt)) = self.active_question_step() else {
            return Vec::new();
        };
        let is_last = step + 1 >= total;
        let key = (thread_id, request_id);
        let Some(draft) = self.dock.questions.get_mut(&key) else {
            return Vec::new();
        };
        if draft.submitting {
            return Vec::new();
        }
        if prompt.required {
            draft.error = Some("This question is required and cannot be skipped".to_owned());
            return Vec::new();
        }
        draft.error = None;
        let preset = self.loaded.keymap.preset();
        if let Some(pd) = draft.current_mut() {
            pd.selected.clear();
            pd.show_detail = false;
            pd.composer = Composer::new(preset);
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            pd.skipped = true;
        }
        if !is_last {
            draft.step += 1;
            return Vec::new();
        }
        self.submit_question(key)
    }

    /// Handles `Action::DismissQuestion`.
    pub(super) fn dismiss_question(&mut self) -> Vec<Effect> {
        if !self.can_act_on_question() {
            return Vec::new();
        }
        let Some((thread_id, request_id)) = self.active_question_key() else {
            return Vec::new();
        };
        let key = (thread_id.clone(), request_id.clone());
        let Some(draft) = self.dock.questions.get_mut(&key) else {
            return Vec::new();
        };
        if draft.submitting {
            return Vec::new();
        }
        draft.submitting = true;
        draft.error = None;
        vec![Effect::Request(RequestBody::QuestionDismiss {
            thread_id,
            request_id,
        })]
    }

    /// Confirms the current prompt in the docked question, moving on or submitting on the last.
    pub(super) fn confirm_question(&mut self) -> Vec<Effect> {
        if !self.can_act_on_question() {
            return Vec::new();
        }
        let Some((thread_id, request_id, step, total, prompt)) = self.active_question_step() else {
            return Vec::new();
        };
        let is_last = step + 1 >= total;
        let key = (thread_id, request_id);
        let Some(draft) = self.dock.questions.get_mut(&key) else {
            return Vec::new();
        };
        if draft.submitting {
            return Vec::new();
        }
        let Some(pd) = draft.current_mut() else {
            return Vec::new();
        };
        pd.digit_pending = None;
        pd.multi_toggled_chain = false;
        pd.skipped = false;

        let answer = pd.to_answer(&prompt);
        if let Some(problem) = validate_prompt_answer(&prompt, &answer) {
            draft.error = Some(problem);
            return Vec::new();
        }
        draft.error = None;
        if !is_last {
            draft.step += 1;
            return Vec::new();
        }
        self.submit_question(key)
    }

    fn submit_question(&mut self, key: (ThreadId, HarnessRequestId)) -> Vec<Effect> {
        let prompts: Vec<QuestionPrompt> = match self
            .thread
            .as_ref()
            .and_then(|thread| {
                thread.items.as_slice().iter().find(|item| {
                    matches!(&item.kind, ItemKind::Question { request_id, .. } if *request_id == key.1)
                })
            })
            .map(|item| &item.kind)
        {
            Some(ItemKind::Question { prompts, .. }) => prompts.clone(),
            _ => return Vec::new(),
        };
        let Some(draft) = self.dock.questions.get_mut(&key) else {
            return Vec::new();
        };
        let answers: Vec<PromptAnswer> = prompts
            .iter()
            .zip(&draft.prompts)
            .map(|(prompt, pd)| pd.to_answer(prompt))
            .collect();
        draft.submitting = true;
        draft.error = None;
        vec![Effect::Request(RequestBody::QuestionAnswer {
            thread_id: key.0,
            request_id: key.1,
            answers,
        })]
    }

    /// Selects or toggles choice `idx` in the docked question (used by mouse clicks).
    fn click_question_choice(&mut self, idx: usize) {
        if !self.can_act_on_question() {
            return;
        }
        let Some((thread_id, request_id, step, _, prompt)) = self.active_question_step() else {
            return;
        };
        if idx >= prompt.choices.len() {
            return;
        }
        let preset = self.loaded.keymap.preset();
        if let Some(draft) = self.dock.questions.get_mut(&(thread_id, request_id))
            && !draft.submitting
            && let Some(pd) = draft.prompts.get_mut(step)
        {
            pd.digit_pending = None;
            pd.multi_toggled_chain = false;
            pd.select_choice(&prompt, idx, preset);
        }
    }

    /// Whether pressing `Enter` in the conversation should confirm the docked question instead of
    /// opening/folding the block under the cursor.
    pub(super) fn cursor_confirms_question(&self) -> bool {
        match self.block_at_cursor() {
            None => true,
            Some(block) => {
                block.id.level != Level::PullRequest
                    && !self.is_subagent(&block.id)
                    && block.open.is_none()
            }
        }
    }

    /// The open approval item currently under the conversation cursor, if focus is on the
    /// conversation and the cursor is on an open approval card.
    fn focused_open_approval(&self) -> Option<ItemId> {
        if self.focus != Focus::Conversation {
            return None;
        }
        let thread_id = self.thread.as_ref().map(|t| &t.id)?;
        let block = self.block_at_cursor()?;
        if block.id.level != Level::Item {
            return None;
        }
        self.view()
            .items
            .get(&block.id.item)
            .filter(|item| is_open_approval(item, &self.dock, thread_id))
            .map(|item| item.id.clone())
    }

    /// Whether the conversation cursor is currently on an open approval card.
    pub(super) fn cursor_is_on_open_approval(&self) -> bool {
        self.focused_open_approval().is_some()
    }

    /// Answers the targeted open approval card (focused or oldest) with `choice`.
    pub(super) fn answer_approval(&mut self, choice: ApprovalChoice) -> Vec<Effect> {
        let Some(item_id) = self.focused_open_approval().or_else(|| {
            self.view()
                .oldest_open_approval()
                .map(|item| item.id.clone())
        }) else {
            return Vec::new();
        };
        self.answer_approval_item(&item_id, choice)
    }

    /// Answers a specific approval card by `item_id` (used by both keys and card button clicks).
    pub(super) fn answer_approval_item(
        &mut self,
        item_id: &ItemId,
        choice: ApprovalChoice,
    ) -> Vec<Effect> {
        let Some(thread_id) = self.thread.as_ref().map(|t| t.id.clone()) else {
            return Vec::new();
        };
        let Some(item) = self.thread.as_ref().and_then(|t| t.items.get(item_id)) else {
            return Vec::new();
        };
        if !is_open_approval(item, &self.dock, &thread_id) {
            return Vec::new();
        }
        let ItemKind::ApprovalRequest {
            request_id,
            can_always_allow,
            options,
            ..
        } = &item.kind
        else {
            return Vec::new();
        };
        let key = (thread_id.clone(), request_id.clone());
        if self.dock.in_flight_approvals.contains(&key) {
            return Vec::new();
        }
        let Some(option_id) = approval_option_id(options, *can_always_allow, choice) else {
            let what = match choice {
                ApprovalChoice::Approve => "Approve",
                ApprovalChoice::AlwaysAllow => "Always allow",
                ApprovalChoice::Deny => "Deny",
            };
            self.inform(format!("{what} isn't offered for this approval"));
            return Vec::new();
        };
        let request_id = request_id.clone();
        self.dock.in_flight_approvals.insert(key);
        vec![Effect::Request(RequestBody::ApprovalAnswer {
            thread_id,
            request_id,
            option_id,
            message: None,
        })]
    }

    /// Runs a banner recovery action on the open Thread.
    pub(super) fn run_banner_action(&mut self, action: BannerAction) -> Vec<Effect> {
        let Some(thread_id) = self.thread.as_ref().map(|t| t.id.clone()) else {
            return Vec::new();
        };
        self.dock.banner_errors.remove(&thread_id);
        match action {
            BannerAction::ResumeNow => {
                vec![Effect::Request(RequestBody::ThreadResumeNow { thread_id })]
            }
            BannerAction::ResumeAtReset => {
                vec![Effect::Request(RequestBody::ThreadResumeAtReset {
                    thread_id,
                })]
            }
            BannerAction::SwitchProfile => self.open_profile_picker(),
            BannerAction::SetupRetry => {
                vec![Effect::Request(RequestBody::ThreadSetupRetry { thread_id })]
            }
            BannerAction::SetupContinue => {
                vec![Effect::Request(RequestBody::ThreadSetupContinue {
                    thread_id,
                })]
            }
            BannerAction::OpenSetupTerminal => {
                self.open_setup_terminal();
                Vec::new()
            }
            BannerAction::ContinueInterrupted => {
                self.send_message(CONTINUE_INTERRUPTED.to_owned(), Vec::new(), None)
            }
            BannerAction::ApplyProfileSettings => {
                let body = RequestBody::ThreadApplyProfileSettings { thread_id };
                vec![Effect::Request(body)]
            }
            BannerAction::CancelProfileSwitch => {
                let body = RequestBody::ThreadCancelProfileSwitch { thread_id };
                vec![Effect::Request(body)]
            }
        }
    }

    /// Switches to the last Tab named `setup` in the open Thread's layout.
    fn open_setup_terminal(&mut self) {
        let tab_id = self.view().layout().and_then(|layout| {
            layout.tabs.iter().rev().find_map(|tab| match &tab.kind {
                TabKind::Terminal {
                    name: Some(name), ..
                } if name == SETUP_TAB => Some(tab.id.clone()),
                _ => None,
            })
        });
        match tab_id {
            Some(id) => self.open_tab(Some(id)),
            None => self.inform("No setup Terminal Tab is open for this Thread".to_owned()),
        }
    }

    /// Opens the Switch profile picker popup for the open Thread, fetching `HarnessList` if
    /// needed.
    fn open_profile_picker(&mut self) -> Vec<Effect> {
        if self.thread.is_none() {
            return Vec::new();
        }
        self.open_popup(Popup::Picker {
            kind: PickerKind::Profiles,
            query: String::new(),
            selected: None,
        });
        self.request_harnesses_if_needed().into_iter().collect()
    }

    /// Switches the open Thread to the Harness profile `slug`.
    pub(super) fn switch_profile(&mut self, slug: String) -> Vec<Effect> {
        let Some(thread_id) = self.thread.as_ref().map(|t| t.id.clone()) else {
            return Vec::new();
        };
        if self
            .index
            .thread(&thread_id)
            .is_some_and(|t| t.profile == slug)
        {
            self.inform(format!("Already using profile `{slug}`"));
            return Vec::new();
        }
        vec![Effect::Request(RequestBody::ThreadSetOptions {
            thread_id,
            options: ThreadOptions {
                profile: Some(slug),
                ..ThreadOptions::default()
            },
            on_background_work: None,
        })]
    }

    /// Handles clicks on the dock.
    pub(super) fn click_dock(&mut self, hit: DockHit) -> Vec<Effect> {
        match hit {
            DockHit::Choice(idx) => {
                self.set_focus(Focus::Composer);
                self.click_question_choice(idx);
                Vec::new()
            }
            DockHit::Back => {
                self.set_focus(Focus::Composer);
                self.question_back();
                Vec::new()
            }
            DockHit::Skip => {
                self.set_focus(Focus::Composer);
                self.skip_question()
            }
            DockHit::Dismiss => {
                self.set_focus(Focus::Composer);
                self.dismiss_question()
            }
            DockHit::Banner(action) => self.run_banner_action(action),
        }
    }

    /// Handles Steady's responses to dock and approval requests.
    pub(super) fn dock_answered(&mut self, body: RequestBody, outcome: Outcome) -> Vec<Effect> {
        match (body, outcome) {
            (
                RequestBody::QuestionAnswer {
                    thread_id,
                    request_id,
                    ..
                },
                Outcome::Result(ResponseBody::QuestionAnswered),
            ) => {
                let key = (thread_id, request_id);
                self.dock.questions.remove(&key);
                self.dock.settled.insert(key);
                self.popover.clear_open();
            }
            (
                RequestBody::QuestionDismiss {
                    thread_id,
                    request_id,
                },
                Outcome::Result(ResponseBody::QuestionDismissed),
            ) => {
                let key = (thread_id, request_id);
                self.dock.questions.remove(&key);
                self.dock.settled.insert(key);
                self.popover.clear_open();
                self.set_focus(Focus::Composer);
                self.inform("Dismissed the question; reply in the Thread".to_owned());
            }
            (
                RequestBody::QuestionAnswer {
                    thread_id,
                    request_id,
                    ..
                }
                | RequestBody::QuestionDismiss {
                    thread_id,
                    request_id,
                },
                Outcome::Error(RequestError {
                    code: ErrorCode::AlreadyAnswered,
                    message,
                    ..
                }),
            ) => {
                let key = (thread_id, request_id);
                self.dock.questions.remove(&key);
                self.dock.settled.insert(key);
                self.popover.clear_open();
                self.inform(message);
            }
            (
                RequestBody::QuestionAnswer {
                    thread_id,
                    request_id,
                    ..
                }
                | RequestBody::QuestionDismiss {
                    thread_id,
                    request_id,
                },
                Outcome::Error(error),
            ) => {
                if let Some(draft) = self.dock.questions.get_mut(&(thread_id, request_id)) {
                    draft.submitting = false;
                    draft.error = Some(error.message.clone());
                }
                self.fail(error.message);
            }
            (
                RequestBody::ApprovalAnswer {
                    thread_id,
                    request_id,
                    ..
                },
                Outcome::Result(ResponseBody::ApprovalAnswered),
            ) => {
                let key = (thread_id, request_id);
                self.dock.in_flight_approvals.remove(&key);
                self.dock.settled.insert(key);
            }
            (
                RequestBody::ApprovalAnswer {
                    thread_id,
                    request_id,
                    ..
                },
                Outcome::Error(RequestError {
                    code: ErrorCode::AlreadyAnswered,
                    message,
                    ..
                }),
            ) => {
                let key = (thread_id, request_id);
                self.dock.in_flight_approvals.remove(&key);
                self.dock.settled.insert(key);
                self.inform(message);
            }
            (
                RequestBody::ApprovalAnswer {
                    thread_id,
                    request_id,
                    ..
                },
                Outcome::Error(error),
            ) => {
                self.dock
                    .in_flight_approvals
                    .remove(&(thread_id, request_id));
                self.fail(error.message);
            }
            (
                RequestBody::ThreadResumeNow { thread_id },
                Outcome::Result(ResponseBody::ThreadResumed),
            ) => {
                self.dock.banner_errors.remove(&thread_id);
                self.dock.scheduled_resume.remove(&thread_id);
                self.inform("Resuming Thread now".to_owned());
            }
            (
                RequestBody::ThreadResumeAtReset { thread_id },
                Outcome::Result(ResponseBody::ThreadResumeScheduled { resume_at }),
            ) => {
                self.dock.banner_errors.remove(&thread_id);
                self.dock.scheduled_resume.insert(thread_id, resume_at);
                let when = self.view().format_reset_time(resume_at);
                self.inform(format!("Scheduled to resume at {when}"));
            }
            (
                RequestBody::ThreadResumeNow { thread_id }
                | RequestBody::ThreadResumeAtReset { thread_id },
                Outcome::Error(RequestError {
                    code: ErrorCode::NotWaitingForReset,
                    ..
                }),
            ) => {
                self.dock.banner_errors.remove(&thread_id);
                self.dock.scheduled_resume.remove(&thread_id);
            }
            (
                RequestBody::ThreadResumeNow { thread_id }
                | RequestBody::ThreadResumeAtReset { thread_id },
                Outcome::Error(error),
            ) => {
                self.dock
                    .banner_errors
                    .insert(thread_id, error.message.clone());
                self.fail(error.message);
            }
            (
                RequestBody::ThreadSetupRetry { thread_id },
                Outcome::Result(ResponseBody::ThreadSetupRetried),
            ) => {
                self.dock.banner_errors.remove(&thread_id);
                self.inform("Retrying Worktree setup".to_owned());
            }
            (
                RequestBody::ThreadSetupContinue { thread_id },
                Outcome::Result(ResponseBody::ThreadSetupContinued),
            ) => {
                self.dock.banner_errors.remove(&thread_id);
                self.inform("Continuing without Worktree setup".to_owned());
            }
            (
                RequestBody::ThreadSetupRetry { thread_id }
                | RequestBody::ThreadSetupContinue { thread_id },
                Outcome::Error(RequestError {
                    code: ErrorCode::SetupNotFailed,
                    ..
                }),
            ) => {
                // Another Device already resolved the failed setup; treat as already done.
                self.dock.banner_errors.remove(&thread_id);
            }
            (
                RequestBody::ThreadSetupRetry { thread_id }
                | RequestBody::ThreadSetupContinue { thread_id },
                Outcome::Error(error),
            ) => {
                self.dock
                    .banner_errors
                    .insert(thread_id, error.message.clone());
                self.fail(error.message);
            }
            (
                RequestBody::ThreadSetOptions {
                    options,
                    on_background_work,
                    ..
                },
                Outcome::Result(ResponseBody::ThreadOptionsSet { thread }),
            ) => {
                self.index.apply_options(&thread);
                if let Some(profile) = options.profile {
                    // One that waits leaves the Thread as it was.
                    let waits = on_background_work == Some(ProfileSwitchTiming::WhenFinished)
                        && thread.profile != profile;
                    self.inform(if waits {
                        format!("Switching to {profile} once the Background work finishes")
                    } else {
                        format!("Switched profile to {profile}")
                    });
                } else if let Some(model) = options.model {
                    if model.is_empty() {
                        self.inform("Reset model to default".to_owned());
                    } else {
                        self.inform(format!("Switched model to {model}"));
                    }
                } else if let Some(effort) = options.effort {
                    if effort.is_empty() {
                        self.inform("Reset effort to default".to_owned());
                    } else {
                        self.inform(format!("Set effort to {effort}"));
                    }
                } else if !options.model_options.is_empty() {
                    self.inform("Updated model option".to_owned());
                } else {
                    let message = match (options.plan_mode, options.access_level) {
                        (Some(true), _) => Some("Plan mode on".to_owned()),
                        (Some(false), Some(level)) | (None, Some(level)) => {
                            Some(format!("Mode: {}", super::access_level_label(level)))
                        }
                        (Some(false), None) => Some("Plan mode off".to_owned()),
                        (None, None) => None,
                    };
                    if let Some(message) = message {
                        self.inform(message);
                    }
                }
            }
            (RequestBody::ThreadSetOptions { .. }, Outcome::Error(error)) => {
                self.fail(error.message);
            }
            (_, Outcome::Result(_)) => {}
            (_, Outcome::Error(error)) => self.fail(error.message),
        }
        Vec::new()
    }
}

/// Local validation of a single prompt answer before advancing/submitting, matching Steady's
/// `stead_harness::request::Question::check`.
fn validate_prompt_answer(prompt: &QuestionPrompt, answer: &PromptAnswer) -> Option<String> {
    if answer.choices.is_empty() {
        if prompt.required && answer.other.is_none() {
            return Some(if prompt.choices.is_empty() {
                "Type an answer before submitting".to_owned()
            } else if prompt.free_text {
                "Select a choice or type an answer".to_owned()
            } else {
                "Select a choice before continuing".to_owned()
            });
        }
        return None;
    }
    let count = u32::try_from(answer.choices.len()).unwrap_or(u32::MAX);
    if let Some(min) = prompt.min_choices
        && count < min
    {
        return Some(format!("Select at least {min} choices"));
    }
    let max = if prompt.multi_select {
        prompt.max_choices
    } else {
        Some(1)
    };
    if let Some(max) = max
        && count > max
    {
        return Some(format!("Select at most {max} choices"));
    }
    None
}

/// Help lines for the currently active dock/approval in `F1` help for `of`, read from the live
/// keymap. `focused_approval` is the open approval currently under the visible conversation cursor
/// (when `of == Context::Conversation`), falling back to the oldest open approval.
pub(crate) fn help_group(
    view: &ViewState<'_>,
    of: Context,
    focused_approval: Option<&ItemId>,
) -> Option<(String, Vec<crate::keymap::HelpEntry>)> {
    use crate::keymap::HelpEntry;
    if view.tab_id().is_some() || view.full_screen.is_some() || view.terminal_popup.is_some() {
        return None;
    }
    let keymap = &view.loaded.keymap;
    let entry = |keys: Vec<String>, description: &str| HelpEntry {
        keys,
        description: description.to_owned(),
    };

    if !view.is_editing_pending()
        && matches!(of, Context::Composer(_) | Context::Conversation)
        && let Some(docked) = view.dock()
    {
        match docked {
            Docked::Question(q) => {
                let in_composer = matches!(of, Context::Composer(_));
                let mut entries = Vec::new();
                if !q.prompt.choices.is_empty() {
                    entries.push(entry(
                        vec!["1-9".to_owned()],
                        if q.prompt.multi_select {
                            "Toggle a choice (empty composer)"
                        } else {
                            "Select a choice (empty composer)"
                        },
                    ));
                    if in_composer {
                        entries.push(entry(
                            vec!["Up".to_owned(), "Down".to_owned()],
                            "Browse choices and previews",
                        ));
                    }
                }
                let submit_action = if of == Context::Conversation {
                    Action::Open
                } else {
                    Action::Send
                };
                if let Some(key) = keymap.key_for(of, submit_action) {
                    entries.push(entry(
                        vec![key],
                        if q.is_last() {
                            "Submit all answers"
                        } else {
                            "Confirm and next question"
                        },
                    ));
                }
                if q.step > 0 {
                    let mut back_keys = Vec::new();
                    if in_composer {
                        back_keys.push("Left".to_owned());
                    }
                    if !(in_composer && keymap.preset() == Preset::Emacs)
                        && is_alt_left_unbound(keymap, of)
                    {
                        back_keys.push("A-Left".to_owned());
                    }
                    if let Some(bound) = keymap.key_for(of, Action::PreviousQuestion)
                        && !back_keys.contains(&bound)
                    {
                        back_keys.push(bound);
                    }
                    if !back_keys.is_empty() {
                        entries.push(entry(back_keys, "Back to the previous question"));
                    }
                }
                if !q.prompt.required
                    && let Some(key) = keymap.key_for(of, Action::SkipQuestion)
                {
                    entries.push(entry(vec![key], "Skip this optional question"));
                }
                if let Some(key) = keymap.key_for(of, Action::DismissQuestion) {
                    entries.push(entry(
                        vec![key],
                        "Dismiss the question to reply in the Thread",
                    ));
                }
                if !entries.is_empty() {
                    return Some(("question".to_owned(), entries));
                }
            }
            _ => {
                let actions = docked.banner_actions();
                if !actions.is_empty() {
                    let entries = actions
                        .into_iter()
                        .enumerate()
                        .map(|(i, action)| entry(vec![(i + 1).to_string()], action.label()))
                        .collect();
                    let label = match of {
                        Context::Composer(ComposerMode::Insert) => {
                            "banner (NORMAL or conversation)".to_owned()
                        }
                        Context::Composer(ComposerMode::Emacs) => {
                            "banner (conversation)".to_owned()
                        }
                        _ => "banner".to_owned(),
                    };
                    return Some((label, entries));
                }
            }
        }
    }

    let cursor_on_open_approval = focused_approval
        .and_then(|id| view.items.get(id))
        .filter(|item| view.is_open_approval(item));
    let target_approval = cursor_on_open_approval.or_else(|| view.oldest_open_approval());
    if let Some(item) = target_approval
        && let ItemKind::ApprovalRequest {
            can_always_allow,
            options,
            ..
        } = &item.kind
    {
        let mut resolved: Vec<(ResolvedApprovalKey, &'static str)> = Vec::new();
        if let Some(key) =
            resolve_approval_key(keymap, of, Action::Approve, 'y', Action::CopyItem, false)
        {
            resolved.push((key, "Approve the open request"));
        }
        if approval_offers_always(options, *can_always_allow)
            && let Some(key) = resolve_approval_key(
                keymap,
                of,
                Action::AlwaysAllow,
                'Y',
                Action::CopyThreadId,
                false,
            )
        {
            resolved.push((key, "Always allow the open request"));
        }
        // In Conversation with an active Find match off the approval card, default `n` runs
        // `FindNext` instead of `Deny` unless `Deny` is explicitly bound in Conversation/Global.
        let find_takes_default_deny = of == Context::Conversation
            && view.find.is_some()
            && cursor_on_open_approval.is_none()
            && keymap
                .key_for(Context::Conversation, Action::Deny)
                .is_none();
        if !find_takes_default_deny
            && let Some(key) =
                resolve_approval_key(keymap, of, Action::Deny, 'n', Action::FindNext, false)
        {
            resolved.push((key, "Deny the open request"));
        }
        if !resolved.is_empty() {
            let first_fallback = resolved[0].0.fallback;
            let uniform = resolved.iter().all(|(r, _)| r.fallback == first_fallback);
            let (label, entries) = if uniform {
                let label = match first_fallback {
                    Some(fb) => format!("approval ({})", fb.label()),
                    None => "approval".to_owned(),
                };
                let entries = resolved
                    .into_iter()
                    .map(|(r, desc)| entry(vec![r.key], desc))
                    .collect();
                (label, entries)
            } else {
                let entries = resolved
                    .into_iter()
                    .map(|(r, desc)| {
                        let desc = match r.fallback {
                            Some(fb) => format!("{desc} ({})", fb.label()),
                            None => desc.to_owned(),
                        };
                        HelpEntry {
                            keys: vec![r.key],
                            description: desc,
                        }
                    })
                    .collect();
                ("approval".to_owned(), entries)
            };
            return Some((label, entries));
        }
    }
    None
}
