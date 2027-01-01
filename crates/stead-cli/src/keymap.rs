//! Which key does what. Key events go in; actions, or "pass through", come out.
//!
//! A [`Keymap`] is built from a [`Preset`] and `[keys]` in the user's `config.toml` ([`KeysConfig`]).
//! [`Keymap::resolve`] looks a key up in the global layer, then in the focused region's context,
//! and passes it through if neither has it. [`Keymap::help`] lists what is bound. Nothing here
//! touches a terminal, a file or a clock.

mod action;
mod config;
mod key;
mod option;
mod preset;

use std::fmt;
use std::time::Duration;

use ratatui::crossterm::event::KeyEvent;
use stead_protocol::request::Page;

pub use action::Action;
pub use config::{
    Bindings, ComposerBindings, KeyCommand, KeysConfig, KeysError, OnExit, PageBindings, Preset,
    Remap, RunIn,
};
use key::Key;
pub(crate) use key::control_character;

/// `event` in the one form that every way terminals report it comes down to.
pub(crate) fn canonical(event: KeyEvent) -> KeyEvent {
    Key::from(event).event()
}

/// How long the program of a Terminal waits for a key that may start a sequence, such as `C-\`.
pub const SEQUENCE_TIME: Duration = Duration::from_millis(500);

/// Where a binding acts. It shows as the name of its table under `[keys]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Context {
    /// The global layer, which acts whatever has the focus. As the focus itself, it means that
    /// nothing else has it.
    Global,
    /// The sidebar.
    Sidebar,
    /// The conversation.
    Conversation,
    /// The composer, in this mode.
    Composer(ComposerMode),
    /// The Pending messages above the composer.
    Pending,
    /// A page without keys of its own, such as Needs you. What is bound here is bound on every
    /// other page too.
    Page,
    /// This page.
    OnPage(Page),
    /// The Settings View.
    Settings,
    /// The diff View, in the right panel or a narrow sheet.
    Diff,
    /// A popup, or a page's search field.
    Popup,
    /// A Terminal, whose program gets every key that isn't bound.
    Terminal,
    /// A Terminal whose program has ended.
    EndedTerminal,
    /// Resize mode, in which the keys move the focused Pane's borders.
    Resize,
}

/// The composer's mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComposerMode {
    /// vim's INSERT, where plain keys are text.
    Insert,
    /// vim's NORMAL.
    Normal,
    /// The emacs preset's only mode, where plain keys are text.
    Emacs,
}

impl Context {
    /// Where a binding for this context is bound: here, and if this is every page, on each.
    fn bound_in(self) -> impl Iterator<Item = Self> {
        let pages = Page::ALL.into_iter().map(Self::OnPage);
        let pages = pages.chain([Self::Settings]);
        std::iter::once(self).chain(pages.filter(move |_| self == Self::Page))
    }

    /// Whether plain keys are text for the composer.
    fn is_writing(self) -> bool {
        matches!(
            self,
            Self::Composer(ComposerMode::Insert | ComposerMode::Emacs)
        )
    }

    /// Whether binding a plain key here would always keep it from being typed.
    fn needs_plain_keys(self) -> bool {
        self.is_writing() || matches!(self, Self::Global | Self::Terminal)
    }

    /// Whether plain keys may be text. A popup may have a field to type in.
    fn may_take_text(self) -> bool {
        self.is_writing() || matches!(self, Self::Popup | Self::Terminal)
    }
}

impl fmt::Display for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Global => "global",
            Self::Sidebar => "sidebar",
            Self::Conversation => "conversation",
            Self::Composer(ComposerMode::Insert) => "composer.insert",
            Self::Composer(ComposerMode::Normal) => "composer.normal",
            Self::Composer(ComposerMode::Emacs) => "composer.emacs",
            Self::Pending => "pending",
            Self::Page => "page",
            Self::OnPage(Page::Workflows) => "page.workflows",
            Self::OnPage(Page::PullRequests) => "page.pull_requests",
            Self::OnPage(Page::Issues) => "page.issues",
            Self::OnPage(Page::Usage) => "page.usage",
            Self::Settings => "page.settings",
            Self::Diff => "diff",
            Self::Popup => "popup",
            Self::Terminal => "terminal",
            Self::EndedTerminal => "ended_terminal",
            Self::Resize => "resize",
        })
    }
}

/// The keys of a sequence that isn't complete yet. Whoever calls [`Keymap::resolve`] keeps it
/// between keys, and drops it when the focus moves or the keymap is replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    keys: Vec<KeyEvent>,
    after_prefix: bool,
    /// How long ago the last of them was pressed, as far as [`wait`](Self::wait) was told.
    waited: Duration,
}

impl Pending {
    /// Whether the sequence began with the prefix key, which the PREFIX badge shows.
    pub fn after_prefix(&self) -> bool {
        self.after_prefix
    }

    /// Gives the sequence up, and returns the keys it held.
    pub fn take(&mut self) -> Vec<KeyEvent> {
        std::mem::take(self).keys
    }

    /// Gives the sequence up in a Terminal, and returns the keys for its program. One that began
    /// with the prefix key is Stead's own, and stays.
    pub fn give_up(&mut self) -> Vec<KeyEvent> {
        if self.after_prefix {
            Vec::new()
        } else {
            self.take()
        }
    }

    /// Lets time pass in a Terminal, and [gives the sequence up](Self::give_up) once its program
    /// has waited [`SEQUENCE_TIME`] for the keys.
    pub fn wait(&mut self, passed: Duration) -> Vec<KeyEvent> {
        if self.keys.is_empty() {
            return Vec::new();
        }
        self.waited = self.waited.saturating_add(passed);
        match self.time_left() {
            Some(Duration::ZERO) => self.give_up(),
            _ => Vec::new(),
        }
    }

    /// How much longer the program would have to wait, if it does.
    pub fn time_left(&self) -> Option<Duration> {
        let is_waiting = !self.keys.is_empty() && !self.after_prefix;
        is_waiting.then(|| SEQUENCE_TIME.saturating_sub(self.waited))
    }
}

/// What a key comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Do this.
    Action(Action),
    /// Run this `[[keys.command]]`.
    Command(KeyCommand),
    /// It may be part of a sequence. The next key tells.
    Pending,
    /// It ended a sequence that isn't bound. It does nothing.
    Unbound,
    /// The keys belong to whatever has the focus. They are more than one when a sequence came to
    /// nothing.
    PassThrough {
        /// The keys, in order.
        keys: Vec<KeyEvent>,
        /// Set when the key looks like an Alt chord that the terminal turned into a character.
        option_hint: Option<OptionHint>,
    },
}

/// A sign that the user pressed an Alt chord with a Mac's Option key and the terminal typed a
/// character instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionHint {
    /// The character that arrived, such as `∆`.
    pub typed: char,
    /// The chord it was probably meant to be, such as `A-j`.
    pub chord: String,
    /// Keys that do the same and start with the prefix key, such as `C-Space Down`.
    pub prefix_form: Option<String>,
}

/// One context's part of the help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpGroup {
    /// The context.
    pub context: Context,
    /// What its keys do.
    pub entries: Vec<HelpEntry>,
}

/// One line of the help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpEntry {
    /// Every binding for it, such as `A-J` and `C-Space j`.
    pub keys: Vec<String>,
    /// What they do: an action's description, or a command.
    pub description: String,
}

/// What a binding does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Action(Action),
    Command(KeyCommand),
}

#[derive(Clone, Debug)]
struct Binding {
    context: Context,
    keys: Vec<Key>,
    target: Target,
}

/// The bindings in force.
#[derive(Clone, Debug)]
pub struct Keymap {
    preset: Preset,
    prefix: Key,
    bindings: Vec<Binding>,
}

impl Default for Keymap {
    /// The vim preset as it comes.
    fn default() -> Self {
        Self::new(&KeysConfig::default()).expect("the vim preset is valid")
    }
}

impl Keymap {
    /// The keymap that `config` describes, or the first thing wrong with it.
    pub fn new(config: &KeysConfig) -> Result<Self, KeysError> {
        let prefix = match &config.prefix {
            None => preset::prefix(config.preset)
                .parse()
                .expect("a preset's prefix is a key"),
            Some(key) => key
                .parse()
                .and_then(|prefix: Key| match prefix.typed() {
                    Some(typed) => Err(format!("`{typed}` could no longer be typed")),
                    None => Ok(prefix),
                })
                .map_err(|problem| KeysError {
                    place: "keys.prefix".to_owned(),
                    key: key.clone(),
                    problem,
                })?,
        };
        let mut keymap = Self {
            preset: config.preset,
            prefix,
            bindings: Vec::new(),
        };
        for (context, keys, action) in preset::bindings(config.preset) {
            let keys = keymap.sequence(context, &keys).expect("a preset's keys");
            keymap.bind(context, keys, Some(Target::Action(action)));
        }
        keymap.remap(config)?;
        Ok(keymap)
    }

    /// Puts the user's bindings over the preset's.
    fn remap(&mut self, config: &KeysConfig) -> Result<(), KeysError> {
        let tables = config.tables().into_iter().flat_map(|(context, table)| {
            table.iter().map(move |(keys, remap)| {
                let target = match remap {
                    Remap::Action(action) => Some(Target::Action(*action)),
                    Remap::None => None,
                };
                (context, format!("[keys.{context}]"), keys, target)
            })
        });
        let commands = config.command.iter().map(|command| {
            (
                Context::Global,
                "[[keys.command]]".to_owned(),
                &command.key,
                Some(Target::Command(command.clone())),
            )
        });

        /// A binding the file has had already, and where.
        struct Seen<'a> {
            context: Context,
            keys: Vec<Key>,
            place: String,
            written: &'a str,
        }
        let mut seen: Vec<Seen<'_>> = Vec::new();
        for (context, place, written, target) in tables.chain(commands) {
            let refused = |problem| KeysError {
                place: place.clone(),
                key: written.clone(),
                problem,
            };
            let keys = self.sequence(context, written).map_err(refused)?;
            if let Some(other) = seen
                .iter()
                .find(|it| it.context == context && it.keys == keys)
            {
                let Seen { place, written, .. } = other;
                return Err(refused(format!("{place} `{written}` binds the same key")));
            }
            if matches!(&target, Some(Target::Command(it)) if it.command.trim().is_empty()) {
                return Err(refused("its command is empty".to_owned()));
            }
            self.bind(context, keys.clone(), target);
            seen.push(Seen {
                context,
                keys,
                place,
                written,
            });
        }

        // Only now, since a later line may free a key that an earlier one needs.
        for short in &self.bindings {
            let longer = self.bindings.iter().find(|it| {
                it.context == short.context
                    && it.keys != short.keys
                    && it.keys.starts_with(&short.keys)
            });
            if let Some(longer) = longer {
                return Err(KeysError {
                    place: format!("[keys.{}]", short.context),
                    key: shown(&short.keys),
                    problem: format!(
                        "`{}` starts with it, so only one can be bound; set the other to \"none\"",
                        shown(&longer.keys)
                    ),
                });
            }
        }
        Ok(())
    }

    /// Reads a key sequence for `context`, or says what is wrong with it.
    fn sequence(&self, context: Context, text: &str) -> Result<Vec<Key>, String> {
        let keys = text
            .split_whitespace()
            .map(|key| match key {
                "prefix" => Ok(self.prefix),
                key => key.parse(),
            })
            .collect::<Result<Vec<Key>, String>>()?;
        let Some(first) = keys.first() else {
            return Err("it names no key".to_owned());
        };
        match first.typed() {
            Some(typed) if context.needs_plain_keys() => {
                Err(format!("`{typed}` could no longer be typed"))
            }
            _ => Ok(keys),
        }
    }

    fn bind(&mut self, context: Context, keys: Vec<Key>, target: Option<Target>) {
        for context in context.bound_in() {
            self.bindings
                .retain(|it| it.context != context || it.keys != keys);
            self.bindings.extend(target.clone().map(|target| Binding {
                context,
                keys: keys.clone(),
                target,
            }));
        }
    }

    /// The preset it started from, which says whether the composer has modes.
    pub fn preset(&self) -> Preset {
        self.preset
    }

    /// The first keys that do `action` while `focus` has the focus, such as `F1`, if there are any.
    /// Its own keys come before the global layer's.
    pub fn key_for(&self, focus: Context, action: Action) -> Option<String> {
        let binding = self
            .acting(focus)
            .find(|it| it.target == Target::Action(action))?;
        Some(shown(&binding.keys))
    }

    /// Every key sequence that does `action` in `context` itself, in the order they were bound.
    pub fn keys_for(&self, context: Context, action: Action) -> Vec<String> {
        let own = self.bindings.iter().filter(|it| it.context == context);
        own.filter(|it| it.target == Target::Action(action))
            .map(|it| shown(&it.keys))
            .collect()
    }

    /// Takes a key press while `focus` has the focus. `pending` holds what came before it.
    pub fn resolve(&self, pending: &mut Pending, focus: Context, event: KeyEvent) -> Resolution {
        let mut events = pending.take();
        events.push(event);
        let keys: Vec<Key> = events.iter().copied().map(Key::from).collect();
        let after_prefix = keys[0] == self.prefix;

        for context in [Context::Global, focus] {
            let mut starting = self
                .bindings
                .iter()
                .filter(|it| it.context == context && it.keys.starts_with(&keys));
            // A binding that starts another one is refused, so a complete one is the only one.
            let Some(binding) = starting.next() else {
                continue;
            };
            if binding.keys.len() > keys.len() {
                *pending = Pending {
                    keys: events,
                    after_prefix,
                    waited: Duration::ZERO,
                };
                return Resolution::Pending;
            }
            return match &binding.target {
                Target::Action(Action::SendPrefix) => Resolution::PassThrough {
                    keys: vec![self.prefix.event()],
                    option_hint: None,
                },
                Target::Action(action) => Resolution::Action(*action),
                Target::Command(command) => Resolution::Command(command.clone()),
            };
        }

        let is_sequence = keys.len() > 1;
        let last = &keys[keys.len() - 1..];
        // A region's half-typed sequence can't keep a key from the global layer. A Terminal's can,
        // since its program gets both keys (#130).
        if is_sequence
            && !after_prefix
            && focus != Context::Terminal
            && self
                .bindings
                .iter()
                .any(|it| it.context == Context::Global && it.keys.starts_with(last))
        {
            return self.resolve(pending, focus, event);
        }
        // Passed on to the composer, the end of a mistyped sequence would be written there.
        if is_sequence && (after_prefix || focus.is_writing()) {
            return Resolution::Unbound;
        }
        Resolution::PassThrough {
            option_hint: if is_sequence {
                None
            } else {
                self.option_hint(focus, keys[0])
            },
            keys: events,
        }
    }

    /// The bindings that act while `focus` has the focus: its own first, except those that the
    /// global layer takes, then the global layer's.
    fn acting(&self, focus: Context) -> impl Iterator<Item = &Binding> {
        let of = |context| self.bindings.iter().filter(move |it| it.context == context);
        let own = of(focus).filter(move |own| {
            focus != Context::Global
                && !of(Context::Global)
                    .any(|it| it.keys.starts_with(&own.keys) || own.keys.starts_with(&it.keys))
        });
        own.chain(of(Context::Global))
    }

    fn option_hint(&self, focus: Context, key: Key) -> Option<OptionHint> {
        let typed = key.typed()?;
        if focus.may_take_text() && option::is_ordinary(typed) {
            return None;
        }
        option::composed_from(typed).find_map(|plain| {
            let chord = Key::alt(plain);
            let meant = self.acting(focus).find(|it| it.keys[0] == chord)?;
            let prefix_form = self
                .acting(focus)
                .find(|it| it.keys[0] == self.prefix && it.target == meant.target);
            Some(OptionHint {
                typed,
                chord: chord.to_string(),
                prefix_form: prefix_form.map(|it| shown(&it.keys)),
            })
        })
    }

    /// The bindings that act while `focus` has the focus, by context: its own, then the global
    /// layer's.
    pub fn help(&self, focus: Context) -> Vec<HelpGroup> {
        let mut bindings: Vec<&Binding> = self.acting(focus).collect();
        // Commands come after the actions, in the file's order.
        bindings.sort_by_key(|it| {
            let action = match it.target {
                Target::Action(action) => Some(action),
                Target::Command(_) => None,
            };
            (it.context != focus, action.is_none(), action)
        });

        let same_context = |a: &&Binding, b: &&Binding| a.context == b.context;
        let same_target = |a: &&Binding, b: &&Binding| a.target == b.target;
        let entry = |bindings: &[&Binding]| HelpEntry {
            keys: bindings.iter().map(|it| shown(&it.keys)).collect(),
            description: match &bindings[0].target {
                Target::Action(action) => action.description(),
                Target::Command(command) => command.command.clone(),
            },
        };
        bindings
            .chunk_by(same_context)
            .map(|group| HelpGroup {
                context: group[0].context,
                entries: group.chunk_by(same_target).map(entry).collect(),
            })
            .collect()
    }
}

/// The help's entries for keys that have no names in `config.toml`, from each one's keys and what
/// they do.
pub(crate) fn unnamed_keys(keys: &[(&[&str], &str)]) -> Vec<HelpEntry> {
    let entries = keys.iter().map(|(keys, description)| HelpEntry {
        keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        description: (*description).to_owned(),
    });
    entries.collect()
}

/// `keys` as `config.toml` writes them, with the prefix key by its own name.
fn shown(keys: &[Key]) -> String {
    let keys: Vec<String> = keys.iter().map(Key::to_string).collect();
    keys.join(" ")
}
