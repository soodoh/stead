//! The composer: a text editor with vim's modes or emacs's chords. Keys and text go in; the text,
//! its rows with the cursor's place in them, the mode and [`ComposerAction`]s come out.
//!
//! It knows nothing of Threads, so any page can have one:
//! [`render::composer`](crate::render::composer) draws it.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use stead_protocol::thread_log::StoredAttachment;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::config::{self, Chips};
use crate::keymap::{ComposerMode, Preset, canonical};
use crate::text::{TAB, one_line, printable, truncate};

/// How many edits can be undone.
const UNDO_STEPS: usize = 100;

/// What a [`Chip`] stands for, which says how `[chips]` in `config.toml` has it look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipKind {
    /// A command, such as `/clear`.
    Command,
    /// A skill, such as `$review`.
    Skill,
    /// A file, such as `@src/main.rs`.
    File,
    /// An image, such as `[Image 1]`.
    Image,
}

impl ChipKind {
    /// How `chips` has it look.
    pub(crate) fn look(self, chips: &Chips) -> &config::Chip {
        match self {
            Self::Command => &chips.commands,
            Self::Skill => &chips.skills,
            Self::File => &chips.files,
            Self::Image => &chips.images,
        }
    }

    /// What shows for `text`: an icon and a name.
    pub(crate) fn label(self, text: &str, chips: &Chips) -> String {
        if chips.plain {
            return text.to_owned();
        }
        let name = match self {
            Self::Command | Self::Skill => text
                .strip_prefix("/skill:")
                .unwrap_or_else(|| text.trim_start_matches(['/', '$'])),
            // An attached file's is its label, and a mentioned one's its path.
            Self::File => match text.strip_prefix('[').and_then(|it| it.strip_suffix(']')) {
                Some(name) => name,
                None => {
                    let path = text.trim_start_matches('@').trim_end_matches('/');
                    path.rsplit('/').next().unwrap_or(path)
                }
            },
            Self::Image => text.trim_matches(['[', ']']),
        };
        let icon = &self.look(chips).icon;
        let gap = if icon.is_empty() { "" } else { " " };
        format!(" {icon}{gap}{name} ")
    }
}

/// Text that shows as an icon and a name, and that the cursor can't go into. What is saved and
/// sent is the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    kind: ChipKind,
    text: String,
}

impl Chip {
    /// A chip for `text`, which is put on one line.
    pub fn new(kind: ChipKind, text: &str) -> Self {
        Self {
            kind,
            text: one_line(text),
        }
    }
}

/// Names that turn into chips when typed by hand or loaded from plain text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownChips {
    /// Command names without the leading `/` (matched only at the start of the text).
    pub commands: BTreeSet<String>,
    /// Skill names without the leading `$`, `/`, or `/skill:`.
    pub skills: BTreeSet<String>,
    /// File paths without the leading `@`.
    pub files: BTreeSet<String>,
}

impl KnownChips {
    /// Whether no command, skill, or file names are known.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty() && self.skills.is_empty() && self.files.is_empty()
    }

    /// The chip kind for a whitespace-delimited `token`, if it names something known.
    /// Commands only match when `at_start` is true.
    pub fn classify(&self, token: &str, at_start: bool) -> Option<ChipKind> {
        if let Some(name) = token.strip_prefix("/skill:")
            && self.skills.contains(name)
        {
            return Some(ChipKind::Skill);
        }
        if let Some(name) = token.strip_prefix('/') {
            if at_start && self.commands.contains(name) {
                return Some(ChipKind::Command);
            }
            return self.skills.contains(name).then_some(ChipKind::Skill);
        }
        if let Some(name) = token.strip_prefix('$') {
            return self.skills.contains(name).then_some(ChipKind::Skill);
        }
        if let Some(path) = token.strip_prefix('@') {
            return self.files.contains(path).then_some(ChipKind::File);
        }
        None
    }
}

/// What a key asks of whoever has the composer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    /// Send the text, which stays until it is [taken](Composer::take).
    Submit,
    /// Leave the composer.
    Cancel,
    /// The user went back past the first message of the history. If there are older ones to load,
    /// [`Composer::recall_older`] goes on to them.
    OlderMessages,
}

/// What a composer has to know to take a key.
#[derive(Clone, Copy, Debug)]
pub struct KeyContext<'a> {
    /// How many columns the text shows in.
    pub width: usize,
    /// How chips look.
    pub chips: &'a Chips,
    /// The messages that were sent from here before, the oldest first.
    pub history: &'a [&'a str],
}

/// Which file a chip stands for. No two files of any composers have the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(u64);

impl FileId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A file that is about to be attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFile {
    /// Its name, without a directory.
    pub name: String,
    /// Whether it is an image, whose chip is numbered rather than named.
    pub is_image: bool,
}

/// A file that a composer has.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerFile {
    id: FileId,
    state: FileState,
    /// Whether it goes out though no chip stands for it, as one from a client without chips.
    loose: bool,
}

/// How far a file is on its way to Steady.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileState {
    /// Steady wasn't heard from about the file with this name.
    Uploading(String),
    Stored(StoredAttachment),
}

/// A chip in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Placed {
    at: Range<usize>,
    kind: ChipKind,
    /// The file that goes out as long as the chip is there.
    file: Option<FileId>,
}

impl Placed {
    fn new(at: Range<usize>, kind: ChipKind) -> Self {
        Self {
            at,
            kind,
            file: None,
        }
    }

    /// The same chip, moved from after `from` to after `to`.
    fn moved(&self, from: usize, to: usize) -> Self {
        Self {
            at: self.at.start - from + to..self.at.end - from + to,
            ..self.clone()
        }
    }

    fn overlaps(&self, range: &Range<usize>) -> bool {
        self.at.start < range.end && range.start < self.at.end
    }
}

/// A text with its chips.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Content {
    text: String,
    /// Where the chips are, in order.
    chips: Vec<Placed>,
}

/// What a character is to the motions by word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Newline,
    Space,
    Word,
    Punctuation,
    /// A word of its own, whatever is next to it.
    Chip,
}

impl Content {
    /// `text` without chips, terminal escape sequences and control characters. Newlines of any
    /// kind become `\n`.
    fn plain(text: &str) -> Self {
        Self {
            text: printable(&text.replace("\r\n", "\n").replace('\r', "\n")),
            chips: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.text.len()
    }

    /// The part at `at`, which has no chip only in part.
    fn part(&self, at: Range<usize>) -> Self {
        let chips = self.chips.iter();
        let chips = chips.filter(|chip| at.start <= chip.at.start && chip.at.end <= at.end);
        Self {
            text: self.text[at.clone()].to_owned(),
            chips: chips.map(|chip| chip.moved(at.start, 0)).collect(),
        }
    }

    /// Puts `with` in the place of the part at `at`.
    fn replace(&mut self, at: Range<usize>, with: &Self) {
        self.text.replace_range(at.clone(), &with.text);
        let before = self.chips.iter().filter(|chip| chip.at.end <= at.start);
        let new = with.chips.iter().map(|chip| chip.moved(0, at.start));
        let after = self.chips.iter().filter(|chip| at.end <= chip.at.start);
        let after = after.map(|chip| chip.moved(at.end, at.start + with.len()));
        self.chips = before.cloned().chain(new).chain(after).collect();
    }

    /// Makes a chip of the part at `at`, which is in the order of the others.
    fn add_chip(&mut self, chip: Placed) {
        self.chips.push(chip);
        self.chips.sort_by_key(|chip| chip.at.start);
    }

    /// Whether a chip is in the part at `at`, as far as `counts` says.
    fn is_taken(&self, at: &Range<usize>, counts: impl Fn(&Placed) -> bool) -> bool {
        let mut chips = self.chips.iter();
        chips.any(|chip| chip.overlaps(at) && counts(chip))
    }

    /// Where the label is that stands for `file` with no file yet: the place in the text, and what
    /// sort of chip it makes.
    fn label_of(&self, file: &StoredAttachment) -> Option<(Range<usize>, ChipKind)> {
        let is_free = |at: &Range<usize>| !self.is_taken(at, |chip| chip.file.is_some());
        let name = label_name(&file.name);
        if !file.media_type.starts_with("image/") {
            let found = labels(&self.text, &name).find(|at| is_free(at));
            return Some((found?, ChipKind::File));
        }
        let images = || labels(&self.text, IMAGE).filter(|at| is_free(at));
        // A pasted image is named after its label.
        let stem = name
            .rsplit_once('.')
            .map_or(name.as_str(), |(stem, _)| stem);
        let own = format!("[{stem}]");
        let exact = images().find(|at| self.text[at.clone()] == own);
        if let Some(at) = exact {
            return Some((at, ChipKind::Image));
        }
        // Or it was mentioned with `@`, which keeps the path.
        let mention = self.text.split(char::is_whitespace).find_map(|word| {
            let path = word.strip_prefix('@')?;
            let at = word.as_ptr() as usize - self.text.as_ptr() as usize;
            let at = at..at + word.len();
            let is_it = path.rsplit('/').next() == Some(file.name.as_str());
            (is_it && is_free(&at)).then_some(at)
        });
        match mention {
            Some(at) => Some((at, ChipKind::File)),
            None => images().next().map(|at| (at, ChipKind::Image)),
        }
    }

    /// Has the label at `at` stand for the file `id`.
    fn link(&mut self, at: Range<usize>, kind: ChipKind, id: FileId) {
        self.chips.retain(|chip| !chip.overlaps(&at));
        self.add_chip(Placed {
            at,
            kind,
            file: Some(id),
        });
    }

    /// Makes the chips of `file` words again, or leaves a mention as one without a file.
    fn unlink(&mut self, file: impl Fn(FileId) -> bool) {
        let text = &self.text;
        self.chips.retain_mut(|chip| {
            if !chip.file.is_some_and(&file) {
                return true;
            }
            chip.file = None;
            !text[chip.at.clone()].starts_with('[')
        });
    }

    /// The end of the chip that starts at `at`.
    fn end_of_chip(&self, at: usize) -> Option<usize> {
        let mut chips = self.chips.iter();
        Some(chips.find(|chip| chip.at.start == at)?.at.end)
    }

    /// The end of the character or chip at `at`.
    fn next(&self, at: usize) -> usize {
        self.end_of_chip(at).unwrap_or_else(|| {
            let mut starts = self.chips.iter().map(|chip| chip.at.start);
            let end = starts.find(|start| *start > at).unwrap_or(self.len());
            let character = self.text[at..end].graphemes(true).next();
            at + character.map_or(0, str::len)
        })
    }

    /// The start of the character or chip before `at`.
    fn previous(&self, at: usize) -> usize {
        let before = self.chips.iter().rev().find(|chip| chip.at.end <= at);
        match before {
            Some(chip) if chip.at.end == at => chip.at.start,
            _ => {
                let start = before.map_or(0, |chip| chip.at.end);
                let character = self.text[start..at].graphemes(true).next_back();
                at - character.map_or(0, str::len)
            }
        }
    }

    /// The line that `at` is in, without its newline.
    fn line(&self, at: usize) -> Range<usize> {
        let start = self.text[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let end = self.text[at..].find('\n').map_or(self.len(), |it| at + it);
        start..end
    }

    /// What is at `at`, unless that is the end.
    fn class(&self, at: usize) -> Option<Class> {
        let character = self.text[at..].chars().next()?;
        Some(match character {
            _ if self.end_of_chip(at).is_some() => Class::Chip,
            '\n' => Class::Newline,
            c if c.is_whitespace() => Class::Space,
            c if c.is_alphanumeric() || c == '_' => Class::Word,
            _ => Class::Punctuation,
        })
    }

    /// The end of what is of one class at `at`.
    fn run_end(&self, at: usize) -> usize {
        let class = self.class(at);
        let mut end = self.next(at);
        while class != Some(Class::Chip) && end < self.len() && self.class(end) == class {
            end = self.next(end);
        }
        end
    }

    /// The start of what is of one class before `at`.
    fn run_start(&self, at: usize) -> usize {
        let mut start = self.previous(at);
        let class = self.class(start);
        while class != Some(Class::Chip) && start > 0 {
            let before = self.previous(start);
            if self.class(before) != class {
                break;
            }
            start = before;
        }
        start
    }

    /// Vim's `w`: the start of the next word. An empty line is one.
    fn next_word(&self, at: usize) -> usize {
        let is_in_word = !matches!(self.class(at), Some(Class::Space | Class::Newline) | None);
        let mut to = if is_in_word { self.run_end(at) } else { at };
        loop {
            match self.class(to) {
                Some(Class::Space) => to = self.next(to),
                Some(Class::Newline) => {
                    to += 1;
                    if self.class(to) == Some(Class::Newline) {
                        return to;
                    }
                }
                _ => return to,
            }
        }
    }

    /// Vim's `b`: the start of the word, or of the one before.
    fn previous_word(&self, at: usize) -> usize {
        let mut to = at;
        while to > 0 {
            let before = self.previous(to);
            match self.class(before) {
                Some(Class::Space) => to = before,
                Some(Class::Newline) => {
                    to = before;
                    if to == 0 || self.text[..to].ends_with('\n') {
                        return to;
                    }
                }
                _ => return self.run_start(to),
            }
        }
        to
    }

    /// The end of the word at `at`, or else of the next one.
    fn end_of_word(&self, at: usize) -> usize {
        let mut to = at;
        while matches!(self.class(to), Some(Class::Space | Class::Newline)) {
            to = self.next(to);
        }
        if to < self.len() {
            self.run_end(to)
        } else {
            to
        }
    }
}

/// An edit that goes on with the one before, so that both are undone together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Typed,
    Deleted,
    /// Deleted for `C-y` to put back, with what was killed just before.
    Killed,
}

/// Vim's operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    Delete,
    Change,
}

/// The text being written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composer {
    mode: ComposerMode,
    content: Content,
    /// The byte the cursor is before. In NORMAL it is on what follows.
    cursor: usize,
    /// The operator that waits for its motion.
    operator: Option<Operator>,
    /// What there was before each edit, with the cursor.
    undo: Vec<(Content, usize)>,
    redo: Vec<(Content, usize)>,
    /// The last edit, if the next one may go on with it.
    step: Option<Step>,
    /// What `C-y` puts back.
    killed: Content,
    /// How many messages before the last sent one the one that shows is, if one does. What was
    /// there before is the last thing to undo.
    recalled: Option<usize>,
    /// The column that moving up and down keeps to, through shorter rows.
    column: Option<usize>,
    /// The files of its chips, and those that go out without one. A deleted chip's stays, for
    /// undo to bring it back.
    files: Vec<ComposerFile>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new(Preset::Vim)
    }
}

/// The composer's text as it shows at some width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerRows<'a> {
    /// There is always one.
    pub(crate) rows: Vec<ComposerRow<'a>>,
    /// The row the cursor is in.
    pub(crate) cursor_row: usize,
    /// The column the cursor is in, which is one past the row's width after a full row.
    pub(crate) cursor_column: usize,
}

/// One row of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerRow<'a> {
    /// The columns it is indented by, to line up with the text of the list item it goes on with.
    pub(crate) indent: usize,
    pub(crate) units: Vec<Unit<'a>>,
    at: Range<usize>,
    /// Whether the line ends here, rather than going on in the next row.
    ends_line: bool,
}

/// A character or a chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unit<'a> {
    /// Where it is in the text.
    pub(crate) at: Range<usize>,
    /// What shows.
    pub(crate) shown: Cow<'a, str>,
    pub(crate) chip: Option<ChipKind>,
}

impl Composer {
    /// An empty composer: in INSERT, or without modes in emacs.
    pub fn new(preset: Preset) -> Self {
        Self {
            mode: starting_mode(preset),
            content: Content::default(),
            cursor: 0,
            operator: None,
            undo: Vec::new(),
            redo: Vec::new(),
            step: None,
            killed: Content::default(),
            recalled: None,
            files: Vec::new(),
            column: None,
        }
    }

    /// A composer with `text` in it, and the cursor at its end.
    pub fn with_text(preset: Preset, text: &str) -> Self {
        let content = Content::plain(text);
        Self {
            cursor: content.len(),
            content,
            ..Self::new(preset)
        }
    }

    /// Gets it ready to be written in, as when it gets the focus: vim starts in INSERT.
    pub fn start(&mut self, preset: Preset) {
        self.mode = starting_mode(preset);
        self.settle();
    }

    /// Takes another preset's keys. With the same one as before, the mode stays.
    pub fn set_preset(&mut self, preset: Preset) {
        if (self.mode == ComposerMode::Emacs) != (preset == Preset::Emacs) {
            self.start(preset);
        }
    }

    /// The mode it is in.
    pub fn mode(&self) -> ComposerMode {
        self.mode
    }

    /// The text so far, as it is saved and sent.
    pub fn text(&self) -> &str {
        &self.content.text
    }

    /// The text that wasn't sent yet: what was being written while a sent message is recalled, or
    /// else the text.
    pub fn draft(&self) -> &str {
        match self.undo.last() {
            Some((written, _)) if self.recalled.is_some() => &written.text,
            _ => self.text(),
        }
    }

    /// The text with every chip as a word without any meaning in Markdown, just as long.
    pub(crate) fn text_with_blank_chips(&self) -> String {
        let mut text = self.text().to_owned();
        for Placed { at, .. } in &self.content.chips {
            text.replace_range(at.clone(), &"x".repeat(at.len()));
        }
        text
    }

    /// The byte of the text that the cursor is before, or on in NORMAL.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Inserts `text` at the cursor, without terminal escape sequences and control
    /// characters. Newlines of any kind become `\n`.
    pub fn insert(&mut self, text: &str) {
        self.edit(
            Some(Step::Typed),
            self.cursor..self.cursor,
            &Content::plain(text),
        );
    }

    /// Inserts pasted text, which is undone by itself. Returns where it is.
    pub fn paste(&mut self, text: &str) -> Range<usize> {
        let start = self.cursor;
        let content = Content::plain(text);
        let end = start + content.len();
        self.put(&content);
        start..end
    }

    /// Inserts a chip.
    pub fn insert_chip(&mut self, chip: &Chip) {
        self.put(&Content {
            text: chip.text.clone(),
            chips: vec![Placed::new(0..chip.text.len(), chip.kind)],
        });
    }

    /// Replaces `range` with `chip` as a single undo step, ensuring a trailing space follows it
    /// and leaving the cursor immediately after that space.
    pub fn replace_range_with_chip(&mut self, range: Range<usize>, chip: &Chip) {
        self.operator = None;
        let after = &self.content.text[range.end..];
        let (replace_end, trailing) = match after.chars().next() {
            Some(ch) if ch.is_whitespace() && ch != '\n' => {
                (range.end + ch.len_utf8(), ch.to_string())
            }
            _ => (range.end, " ".to_owned()),
        };
        let mut text = chip.text.clone();
        let chip_end = text.len();
        text.push_str(&trailing);
        let with = Content {
            text,
            chips: vec![Placed::new(0..chip_end, chip.kind)],
        };
        self.edit(None, range.start..replace_end, &with);
    }

    /// Turns a known token ending at the cursor into a chip before a space or newline is typed.
    /// Does nothing inside code spans or fenced code blocks, or in NORMAL mode. Returns where a
    /// file's chip was made.
    pub fn chipify_before_cursor(&mut self, known: &KnownChips) -> Option<Range<usize>> {
        if known.is_empty() || self.mode == ComposerMode::Normal {
            return None;
        }
        let range = self.token_ending_at_cursor()?;
        let blanked = self.text_with_blank_chips();
        if in_ranges(&code_ranges(&blanked, true), range.start) {
            return None;
        }
        let token = &self.content.text[range.clone()];
        let kind = known.classify(token, range.start == 0)?;
        // Text bytes are unchanged, so record the chip without introducing an extra undo stop
        // (for example before a space in emacs mode).
        if self.content.is_taken(&range, |_| true) {
            return None;
        }
        self.content.add_chip(Placed::new(range.clone(), kind));
        (kind == ChipKind::File).then_some(range)
    }

    /// Recognizes known commands, skills, and files already present in the text as chips, without
    /// changing the text bytes or the undo history. Existing chips are kept. When `skip_cursor` is
    /// true, a token touching the cursor is left plain so typing isn't interrupted.
    pub fn recognize_chips(&mut self, known: &KnownChips, skip_cursor: bool) {
        if known.is_empty() {
            return;
        }
        let blanked = self.text_with_blank_chips();
        let cursor = self.cursor;
        let mut changed = false;
        for (range, kind) in chip_ranges(&blanked, known) {
            if skip_cursor && range.start <= cursor && cursor <= range.end {
                continue;
            }
            if !self.content.is_taken(&range, |_| true) {
                self.content.add_chip(Placed::new(range, kind));
                changed = true;
            }
        }
        if changed
            && let Some(Placed { at: range, .. }) = self
                .content
                .chips
                .iter()
                .find(|chip| chip.at.start < self.cursor && self.cursor < chip.at.end)
        {
            self.cursor = if self.mode == ComposerMode::Normal {
                range.start
            } else {
                range.end
            };
        }
    }

    /// The whitespace- and chip-delimited token around the cursor when the cursor is past its
    /// start and outside code.
    pub(crate) fn token_at_cursor(&self) -> Option<Range<usize>> {
        if self.mode == ComposerMode::Normal {
            return None;
        }
        let inside_chip = self
            .content
            .chips
            .iter()
            .any(|chip| chip.at.start < self.cursor && self.cursor < chip.at.end);
        if inside_chip {
            return None;
        }
        let left_chip = self
            .content
            .chips
            .iter()
            .filter(|chip| chip.at.end <= self.cursor)
            .map(|chip| chip.at.end)
            .max()
            .unwrap_or(0);
        let right_chip = self
            .content
            .chips
            .iter()
            .filter(|chip| chip.at.start >= self.cursor)
            .map(|chip| chip.at.start)
            .min()
            .unwrap_or(self.content.len());
        let before = &self.content.text[left_chip..self.cursor];
        let start = before
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(left_chip, |(idx, ch)| left_chip + idx + ch.len_utf8());
        let after = &self.content.text[self.cursor..right_chip];
        let end = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(right_chip, |(idx, _)| self.cursor + idx);
        if start == self.cursor || start >= end {
            return None;
        }
        let blanked = self.text_with_blank_chips();
        if in_ranges(&code_ranges(&blanked, true), start) {
            return None;
        }
        Some(start..end)
    }

    /// Whether a recalled sent message is currently showing.
    pub(crate) fn is_recalled(&self) -> bool {
        self.recalled.is_some()
    }

    fn token_ending_at_cursor(&self) -> Option<Range<usize>> {
        let range = self.token_at_cursor()?;
        (range.end == self.cursor).then_some(range)
    }

    /// The files that go out with the text: those of its chips in their order, and then those
    /// that no chip stands for.
    pub fn attachments(&self) -> Vec<StoredAttachment> {
        self.listed(&self.content)
    }

    /// The files that go out with the [draft](Self::draft).
    pub fn draft_attachments(&self) -> Vec<StoredAttachment> {
        self.listed(self.written())
    }

    /// The files that no chip stands for.
    pub(crate) fn loose_attachments(&self) -> impl Iterator<Item = &StoredAttachment> {
        let loose = self.files.iter().filter(|file| file.loose);
        loose.filter_map(ComposerFile::stored)
    }

    fn listed(&self, content: &Content) -> Vec<StoredAttachment> {
        let mut ids: Vec<FileId> = Vec::new();
        for id in content.chips.iter().filter_map(|chip| chip.file) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let chipped = ids.iter().filter_map(|id| self.file(*id)?.stored());
        chipped.chain(self.loose_attachments()).cloned().collect()
    }

    fn file(&self, id: FileId) -> Option<&ComposerFile> {
        self.files.iter().find(|file| file.id == id)
    }

    /// The content that wasn't sent yet, as [`draft`](Self::draft) is its text.
    fn written(&self) -> &Content {
        match self.undo.last() {
            Some((written, _)) if self.recalled.is_some() => written,
            _ => &self.content,
        }
    }

    fn written_mut(&mut self) -> &mut Content {
        match self.undo.last_mut() {
            Some((written, _)) if self.recalled.is_some() => written,
            _ => &mut self.content,
        }
    }

    /// Has these files, and no others but those on their way, go out with the text. Each takes
    /// the chip of its label, if the text has one.
    pub fn set_attachments(&mut self, attachments: Vec<StoredAttachment>) {
        let stored: Vec<_> = self
            .files
            .iter()
            .filter(|file| file.stored().is_some())
            .map(|file| file.id)
            .collect();
        self.written_mut().unlink(|id| stored.contains(&id));
        for file in &mut self.files {
            file.loose = false;
        }
        let mut taken = Vec::new();
        for attachment in attachments {
            let is_it = |file: &&ComposerFile| {
                !taken.contains(&file.id)
                    && file
                        .stored()
                        .is_some_and(|it| it.content_ref == attachment.content_ref)
            };
            let id = self.files.iter().find(is_it).map(|file| file.id);
            let id = id.unwrap_or_else(FileId::next);
            taken.push(id);
            self.hold(id, attachment);
        }
    }

    /// Adds these files to the ones that are there already.
    pub fn attach(&mut self, attachments: impl IntoIterator<Item = StoredAttachment>) {
        for attachment in attachments {
            let listed = self.listed(self.written());
            let is_there = listed
                .iter()
                .any(|it| it.content_ref == attachment.content_ref);
            if !is_there || self.written().label_of(&attachment).is_some() {
                self.hold(FileId::next(), attachment);
            }
        }
    }

    /// Takes a stored file, which takes the chip of its label or else goes out without one.
    fn hold(&mut self, id: FileId, attachment: StoredAttachment) {
        let label = self.written().label_of(&attachment);
        let loose = label.is_none();
        if let Some((at, kind)) = label {
            self.written_mut().link(at, kind, id);
        }
        self.files.retain(|file| file.id != id);
        self.files.push(ComposerFile {
            id,
            state: FileState::Stored(attachment),
            loose,
        });
    }

    /// Gives the files without chips those of the labels that have come into the text.
    fn link_loose(&mut self) {
        for at in 0..self.files.len() {
            let file = &self.files[at];
            let Some(attachment) = file.stored().filter(|_| file.loose) else {
                continue;
            };
            if let Some((range, kind)) = self.content.label_of(attachment) {
                let id = file.id;
                self.content.link(range, kind, id);
                self.files[at].loose = false;
            }
        }
    }

    /// Hands out the files, which leave the composer.
    pub fn take_attachments(&mut self) -> Vec<StoredAttachment> {
        let taken = self.attachments();
        self.content.unlink(|_| true);
        // Undo may bring a chip back, so its file stays.
        for file in &mut self.files {
            file.loose = false;
        }
        taken
    }

    /// How many files go out with the text, or will once they are stored.
    pub fn file_count(&self) -> usize {
        let on_the_way = self.content.chips.iter().filter(|chip| {
            let file = chip.file.and_then(|id| self.file(id));
            file.is_some_and(|file| file.stored().is_none())
        });
        self.attachments().len() + on_the_way.count()
    }

    /// The name of a file in the text that Steady doesn't have yet.
    pub fn uploading(&self) -> Option<&str> {
        let mut chips = self.content.chips.iter().filter_map(|chip| chip.file);
        chips.find_map(|id| match &self.file(id)?.state {
            FileState::Uploading(name) => Some(name.as_str()),
            FileState::Stored(_) => None,
        })
    }

    /// What to call a pasted image with this extension, after the label that its chip would get.
    pub(crate) fn next_image_name(&self, extension: &str) -> String {
        format!("{IMAGE} {}.{extension}", next_image(&self.content.text))
    }

    /// Puts a chip for `file` at the cursor. Returns what names the file here, for
    /// [`stored`](Self::stored), and the chip's label.
    pub fn insert_file(&mut self, file: &NewFile) -> (FileId, String) {
        let text = self.content.text.clone();
        let (with, id, label) = self.new_chip(&text, file);
        self.put(&with);
        (id, label)
    }

    /// Puts chips for files in the place of parts of the text at `within`, such as the paths in
    /// what was pasted, as a step of its own. The parts are in order, and counted from the start
    /// of `within`.
    pub fn replace_with_files(
        &mut self,
        within: Range<usize>,
        parts: &[(Range<usize>, NewFile)],
    ) -> Vec<FileId> {
        let mut with = self.content.part(within.clone());
        let mut ids = Vec::new();
        // The text that the labels are told apart from.
        let mut labels = self.content.text.clone();
        let mut chips = Vec::new();
        for (at, file) in parts {
            let (chip, id, label) = self.new_chip(&labels, file);
            labels.push_str(&label);
            ids.push(id);
            chips.push((at, chip));
        }
        // From the end, so that the places before stay.
        for (at, chip) in chips.into_iter().rev() {
            with.replace(at.clone(), &chip);
        }
        self.operator = None;
        self.edit(None, within, &with);
        self.keep_cursor_on_text();
        ids
    }

    /// A chip for a file that is on its way, labelled apart from what `text` has.
    fn new_chip(&mut self, text: &str, file: &NewFile) -> (Content, FileId, String) {
        let id = FileId::next();
        let (label, kind) = if file.is_image {
            let number = next_image(text);
            (format!("[{IMAGE} {number}]"), ChipKind::Image)
        } else {
            let name = label_name(&file.name);
            let mut label = format!("[{name}]");
            let mut number = 1;
            while text.contains(&label) {
                number += 1;
                label = format!("[{name} {number}]");
            }
            (label, ChipKind::File)
        };
        self.await_upload(id, &file.name);
        let chip = Placed {
            at: 0..label.len(),
            kind,
            file: Some(id),
        };
        let content = Content {
            text: label.clone(),
            chips: vec![chip],
        };
        (content, id, label)
    }

    /// Has the chip that starts at `at` stand for a file that is on its way.
    pub fn attach_to_chip(&mut self, at: usize, name: &str) -> Option<FileId> {
        let mut chips = self.content.chips.iter_mut();
        let chip = chips.find(|chip| chip.at.start == at && chip.file.is_none())?;
        let id = FileId::next();
        chip.file = Some(id);
        self.await_upload(id, name);
        Some(id)
    }

    /// Takes the file `id`, which is on its way.
    fn await_upload(&mut self, id: FileId, name: &str) {
        self.files.push(ComposerFile {
            id,
            state: FileState::Uploading(name.to_owned()),
            loose: false,
        });
    }

    /// Takes it that Steady stored the file `id`. Returns whether it is one of these.
    pub fn stored(&mut self, id: FileId, attachment: StoredAttachment) -> bool {
        let file = self.files.iter_mut().find(|file| file.id == id);
        file.map(|file| file.state = FileState::Stored(attachment))
            .is_some()
    }

    /// Drops the file `id` that Steady didn't store, with its label in the text. Returns whether
    /// it is one of these.
    pub fn forget_upload(&mut self, id: FileId) -> bool {
        let Some(at) = self.files.iter().position(|file| file.id == id) else {
            return false;
        };
        self.files.remove(at);
        for (content, _) in self.undo.iter_mut().chain(&mut self.redo) {
            content.unlink(|it| it == id);
        }
        self.killed.unlink(|it| it == id);
        let mut chips = self.content.chips.iter();
        let label = chips.find(|chip| chip.file == Some(id));
        let label = label.map(|chip| chip.at.clone());
        self.content.unlink(|it| it == id);
        if let Some(at) = label.filter(|at| self.content.text[at.clone()].starts_with('[')) {
            if self.cursor >= at.end {
                self.cursor -= at.len();
            } else if self.cursor > at.start {
                self.cursor = at.start;
            }
            self.content.replace(at, &Content::default());
            self.settle();
            self.keep_cursor_on_text();
        }
        true
    }

    /// The stored file of the chip at the byte `at`.
    pub fn file_at(&self, at: usize) -> Option<&StoredAttachment> {
        let mut chips = self.content.chips.iter();
        let chip = chips.find(|chip| chip.at.contains(&at))?;
        self.file(chip.file?)?.stored()
    }

    /// Puts `text` in the place of what is there, which can be undone.
    pub fn replace(&mut self, text: &str) {
        self.operator = None;
        let with = Content::plain(text);
        if self.content.text.is_empty() && with.text.is_empty() && self.recalled.take().is_some() {
            // There is nothing to edit, but what was being written goes as well.
            self.redo.clear();
            self.settle();
        }
        self.edit(None, 0..self.content.len(), &with);
        self.link_loose();
        self.keep_cursor_on_text();
    }

    /// Puts `text` before what is there, on lines of its own. The cursor stays where it is
    /// in the text.
    pub fn restore(&mut self, text: &str) {
        self.put_before(Content::plain(text));
        self.link_loose();
    }

    /// Puts what `earlier` has, with its files, before what is there.
    pub(crate) fn restore_from(&mut self, earlier: Self) {
        if self.content.text.is_empty() && self.loose_attachments().next().is_none() {
            *self = earlier;
            return;
        }
        self.files.extend(earlier.files);
        if !earlier.content.text.is_empty() {
            self.put_before(earlier.content);
        }
        self.link_loose();
    }

    fn put_before(&mut self, mut before: Content) {
        if !self.content.text.is_empty() {
            before.text.push('\n');
        }
        let cursor = self.cursor + before.len();
        self.edit(None, 0..0, &before);
        self.cursor = cursor;
        self.keep_cursor_on_text();
    }

    /// Puts what `later` hasn't sent, with its files, after what is there, on lines of its own.
    /// The cursor stays where it is.
    pub(crate) fn append_from(&mut self, later: Self) {
        let mut after = later.written().clone();
        self.files.extend(later.files);
        if !after.text.is_empty() {
            if !self.content.text.is_empty() {
                after.replace(0..0, &Content::plain("\n"));
            }
            let cursor = self.cursor;
            let end = self.content.len();
            self.edit(None, end..end, &after);
            self.cursor = cursor;
        }
        self.link_loose();
        self.keep_cursor_on_text();
    }

    /// Starts a new line. In a Markdown list, it starts the next item, and in an empty item it ends
    /// the list.
    pub fn newline(&mut self) {
        let line = self.content.line(self.cursor);
        let text = self.text_with_blank_chips();
        let is_code = fence_after(None, &text[..line.start]).is_some();
        let marker = list_marker(&text[line.clone()]).filter(|_| !is_code);
        let marker = marker.filter(|(length, _)| self.cursor >= line.start + length);
        let (at, with) = match marker {
            Some((length, _)) if text[line.start + length..line.end].trim().is_empty() => {
                (line, String::new())
            }
            Some((_, next)) => (self.cursor..self.cursor, format!("\n{next}")),
            None => (self.cursor..self.cursor, "\n".to_owned()),
        };
        self.edit(Some(Step::Typed), at, &Content::plain(&with));
        self.keep_cursor_on_text();
    }

    /// Deletes the character before the cursor.
    pub fn backspace(&mut self) {
        let start = self.content.previous(self.cursor);
        self.edit(Some(Step::Deleted), start..self.cursor, &Content::default());
    }

    /// Deletes the character after the cursor, or under it in NORMAL.
    pub fn delete(&mut self) {
        if self.mode == ComposerMode::Normal {
            let line = self.content.line(self.cursor);
            let end = self.content.next(self.cursor).min(line.end);
            self.cut(self.cursor..end);
        } else {
            let end = self.content.next(self.cursor);
            self.edit(Some(Step::Deleted), self.cursor..end, &Content::default());
        }
    }

    /// Moves the cursor one character back. In NORMAL it stays in its line.
    pub fn left(&mut self) {
        if self.mode != ComposerMode::Normal || self.cursor > self.content.line(self.cursor).start {
            self.go_to(self.content.previous(self.cursor));
        }
    }

    /// Moves the cursor one character on. In NORMAL it stays in its line.
    pub fn right(&mut self) {
        if self.mode != ComposerMode::Normal || self.cursor < self.content.line(self.cursor).end {
            self.go_to(self.content.next(self.cursor));
        }
    }

    /// Moves the cursor to the start of its line.
    pub fn home(&mut self) {
        self.go_to(self.content.line(self.cursor).start);
    }

    /// Moves the cursor to the end of its line.
    pub fn end(&mut self) {
        self.go_to(self.content.line(self.cursor).end);
    }

    /// Empties the composer, and returns the text it had. Nothing before it can be undone.
    pub fn take(&mut self) -> String {
        self.settle();
        self.recalled = None;
        self.cursor = 0;
        self.undo.clear();
        self.redo.clear();
        // Without their chips, only the files that never had one stay, and those of what was
        // killed, which `C-y` puts back.
        let killed = &self.killed.chips;
        self.files
            .retain(|file| file.loose || killed.iter().any(|chip| chip.file == Some(file.id)));
        std::mem::take(&mut self.content).text
    }

    /// Leaves INSERT for NORMAL.
    pub fn enter_normal(&mut self) {
        if self.mode == ComposerMode::Insert {
            // As in vim, the cursor goes on what was before it.
            self.left_in_line();
            self.mode = ComposerMode::Normal;
            self.settle();
        }
    }

    /// Forgets an operator that waits for its motion. Returns whether there was one.
    pub fn cancel_operator(&mut self) -> bool {
        self.operator.take().is_some()
    }

    /// Takes a key.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        context: &KeyContext<'_>,
    ) -> Option<ComposerAction> {
        // A key with Cmd held, say, isn't text.
        let foreign = KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META;
        if key.kind == KeyEventKind::Release || key.modifiers.intersects(foreign) {
            return None;
        }
        let key = canonical(key);
        // With an operator waiting, a key is its motion or cancels it.
        if let Some(operator) = self.operator.take() {
            if let (KeyCode::Char(motion), KeyModifiers::NONE) = (key.code, key.modifiers) {
                self.operate(operator, motion);
            }
            return None;
        }
        let is_shifted = key.modifiers.contains(KeyModifiers::SHIFT);
        let modifiers = key.modifiers.difference(KeyModifiers::SHIFT);
        match (key.code, modifiers) {
            (KeyCode::Enter, KeyModifiers::NONE) if !is_shifted => {
                return Some(ComposerAction::Submit);
            }
            (KeyCode::Enter, KeyModifiers::NONE) | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.newline()
            }
            (KeyCode::Up, KeyModifiers::NONE) => {
                return self.go_vertically(false, context);
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                return self.go_vertically(true, context);
            }
            (KeyCode::Left, KeyModifiers::NONE) => self.left(),
            (KeyCode::Right, KeyModifiers::NONE) => self.right(),
            (KeyCode::Left, _) => self.go_to(self.content.previous_word(self.cursor)),
            (KeyCode::Right, _) => self.go_to(self.content.end_of_word(self.cursor)),
            (KeyCode::Home, _) => self.home(),
            (KeyCode::End, _) => self.end(),
            (KeyCode::Delete, _) => self.delete(),
            (code, modifiers) => {
                return match self.mode {
                    ComposerMode::Normal => self.normal_key(code, modifiers, context),
                    _ => self.writing_key(code, modifiers, context),
                };
            }
        }
        None
    }

    /// A key in INSERT or emacs. `Tab` and `C-v` do nothing: one is free for whoever has the
    /// composer, and the other is for pasting.
    fn writing_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        context: &KeyContext<'_>,
    ) -> Option<ComposerAction> {
        const NONE: KeyModifiers = KeyModifiers::NONE;
        const CONTROL: KeyModifiers = KeyModifiers::CONTROL;
        const ALT: KeyModifiers = KeyModifiers::ALT;
        let is_emacs = self.mode == ComposerMode::Emacs;
        match (code, modifiers) {
            (KeyCode::Esc, NONE) if is_emacs => return Some(ComposerAction::Cancel),
            (KeyCode::Esc, NONE) => self.enter_normal(),
            (KeyCode::Char(typed), NONE) => self.insert(typed.encode_utf8(&mut [0; 4])),
            (KeyCode::Backspace, NONE) | (KeyCode::Char('h'), CONTROL) => self.backspace(),
            (KeyCode::Backspace, _) | (KeyCode::Char('w'), CONTROL) => {
                let line = self.content.line(self.cursor);
                let mut start = self.cursor;
                while start > line.start {
                    let before = self.content.previous(start);
                    if self.content.class(before) != Some(Class::Space) {
                        break;
                    }
                    start = before;
                }
                if start > line.start {
                    start = self.content.run_start(start);
                } else if start == self.cursor {
                    // There is nothing before it in the line but the newline.
                    start = self.content.previous(start);
                }
                self.kill(start..self.cursor);
            }
            (KeyCode::Char('u'), CONTROL) => {
                self.kill(self.content.line(self.cursor).start..self.cursor);
            }
            (KeyCode::Char('d'), CONTROL) => self.delete(),
            _ if !is_emacs => {}
            (KeyCode::Char('a'), CONTROL) => self.home(),
            (KeyCode::Char('e'), CONTROL) => self.end(),
            (KeyCode::Char('b'), CONTROL) => self.left(),
            (KeyCode::Char('f'), CONTROL) => self.right(),
            (KeyCode::Char('p'), CONTROL) => {
                return self.go_vertically(false, context);
            }
            (KeyCode::Char('n'), CONTROL) => {
                return self.go_vertically(true, context);
            }
            (KeyCode::Char('b'), ALT) => self.go_to(self.content.previous_word(self.cursor)),
            (KeyCode::Char('f'), ALT) => self.go_to(self.content.end_of_word(self.cursor)),
            (KeyCode::Char('d'), ALT) => {
                self.kill(self.cursor..self.content.end_of_word(self.cursor));
            }
            (KeyCode::Char('k'), CONTROL) => {
                // At the end of a line, it takes the newline.
                let end = match self.content.line(self.cursor).end {
                    end if end == self.cursor => self.content.next(end),
                    end => end,
                };
                self.kill(self.cursor..end);
            }
            (KeyCode::Char('y'), CONTROL) => self.put(&self.killed.clone()),
            (KeyCode::Char('_' | '/'), CONTROL) => self.undo(),
            _ => {}
        }
        None
    }

    fn normal_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        context: &KeyContext<'_>,
    ) -> Option<ComposerAction> {
        if (code, modifiers) == (KeyCode::Char('r'), KeyModifiers::CONTROL) {
            self.redo();
            return None;
        }
        if modifiers != KeyModifiers::NONE {
            return None;
        }
        let line = self.content.line(self.cursor);
        match code {
            KeyCode::Esc => return Some(ComposerAction::Cancel),
            KeyCode::Char('h') | KeyCode::Backspace => self.left(),
            KeyCode::Char('l') => self.right(),
            KeyCode::Char('k') => return self.go_vertically(false, context),
            KeyCode::Char('j') => return self.go_vertically(true, context),
            KeyCode::Char('w') => self.go_to(self.content.next_word(self.cursor)),
            KeyCode::Char('b') => self.go_to(self.content.previous_word(self.cursor)),
            KeyCode::Char('e') => {
                let from = self.content.next(self.cursor);
                let end = self.content.end_of_word(from);
                self.go_to(self.content.previous(end).max(self.cursor));
            }
            KeyCode::Char('0') => self.home(),
            KeyCode::Char('$') => self.end(),
            KeyCode::Char('x') => self.delete(),
            KeyCode::Char('d') => self.operator = Some(Operator::Delete),
            KeyCode::Char('c') => self.operator = Some(Operator::Change),
            KeyCode::Char('D') => self.cut(self.cursor..line.end),
            KeyCode::Char('C') => self.change(self.cursor..line.end),
            KeyCode::Char('u') => self.undo(),
            KeyCode::Char('i') => self.write_from(self.cursor),
            KeyCode::Char('a') => self.write_from(self.content.next(self.cursor).min(line.end)),
            KeyCode::Char('I') => {
                let mut at = line.start;
                while self.content.class(at) == Some(Class::Space) {
                    at = self.content.next(at);
                }
                self.write_from(at);
            }
            KeyCode::Char('A') => self.write_from(line.end),
            _ => {}
        }
        None
    }

    /// Carries out an operator over a motion in the cursor's line: `dw`, `cw`, `dd` or `cc`.
    fn operate(&mut self, operator: Operator, motion: char) {
        let line = self.content.line(self.cursor);
        match (operator, motion) {
            (Operator::Delete, 'w') if self.cursor < line.end => {
                let end = self.content.next_word(self.cursor).min(line.end);
                self.cut(self.cursor..end);
            }
            // As in vim, `cw` leaves the space after the word.
            (Operator::Change, 'w') if self.cursor < line.end => {
                self.change(self.cursor..self.content.run_end(self.cursor));
            }
            (Operator::Change, 'w' | 'c') => self.change(line),
            (Operator::Delete, 'd') => {
                // The last line takes the newline before it.
                let is_last = line.end == self.content.len();
                let start = line.start - usize::from(is_last && line.start > 0);
                self.cut(start..self.content.next(line.end));
                self.home();
            }
            _ => {}
        }
    }

    /// Vim's `d`: deletes what is at `at`.
    fn cut(&mut self, at: Range<usize>) {
        self.edit(None, at, &Content::default());
        self.keep_cursor_on_text();
    }

    /// Vim's `c`: deletes what is at `at` and goes to INSERT there. What is typed next is undone
    /// with it.
    fn change(&mut self, at: Range<usize>) {
        self.write_from(at.start);
        self.edit(Some(Step::Typed), at, &Content::default());
    }

    /// Goes to INSERT at `at`.
    fn write_from(&mut self, at: usize) {
        self.mode = ComposerMode::Insert;
        self.go_to(at);
    }

    /// Deletes what is at `at`, for `C-y` to put back.
    fn kill(&mut self, at: Range<usize>) {
        if at.is_empty() {
            return;
        }
        let part = self.content.part(at.clone());
        if self.step != Some(Step::Killed) {
            self.killed = part;
        } else if at.end == self.cursor {
            self.killed.replace(0..0, &part);
        } else {
            let end = self.killed.len();
            self.killed.replace(end..end, &part);
        }
        self.edit(Some(Step::Killed), at, &Content::default());
    }

    /// Inserts `content`, which is undone by itself. In NORMAL the cursor ends up on its end.
    fn put(&mut self, content: &Content) {
        self.operator = None;
        self.edit(None, self.cursor..self.cursor, content);
        if self.mode == ComposerMode::Normal && !content.text.is_empty() {
            self.left_in_line();
        }
    }

    /// Puts `with` in the place of what is at `at`, and the cursor after it. Every change to the
    /// text that can be undone goes through here. One without a step is undone by itself.
    fn edit(&mut self, step: Option<Step>, at: Range<usize>, with: &Content) {
        if at.is_empty() && with.text.is_empty() {
            return;
        }
        let goes_on = match self.mode {
            // In emacs, each word is undone by itself.
            ComposerMode::Emacs => {
                let is_after_space = self.text()[..at.start].ends_with(char::is_whitespace);
                let starts_word = is_after_space && !with.text.starts_with(char::is_whitespace);
                self.step == step && !(step == Some(Step::Typed) && starts_word)
            }
            // In vim, all of what was done in INSERT is, until the cursor is moved.
            _ => self.step.is_some(),
        };
        if step.is_none() || !goes_on {
            self.save_for_undo();
        }
        self.redo.clear();
        self.recalled = None;
        self.column = None;
        self.step = step;
        self.content.replace(at.clone(), with);
        self.cursor = at.start + with.len();
    }

    fn save_for_undo(&mut self) {
        if self.undo.len() == UNDO_STEPS {
            self.undo.remove(0);
        }
        self.undo.push((self.content.clone(), self.cursor));
    }

    fn undo(&mut self) {
        if let Some(before) = self.undo.pop() {
            let after = self.swap(before);
            self.redo.push(after);
        }
    }

    fn redo(&mut self) {
        if let Some(after) = self.redo.pop() {
            let before = self.swap(after);
            self.undo.push(before);
        }
    }

    /// Puts another text and its cursor in the place of what is there, which it returns.
    fn swap(&mut self, (content, cursor): (Content, usize)) -> (Content, usize) {
        let old = (
            std::mem::replace(&mut self.content, content),
            std::mem::replace(&mut self.cursor, cursor),
        );
        self.recalled = None;
        self.settle();
        self.keep_cursor_on_text();
        old
    }

    /// Ends whatever the next key could go on with.
    fn settle(&mut self) {
        self.operator = None;
        self.step = None;
        self.column = None;
    }

    fn go_to(&mut self, at: usize) {
        self.settle();
        self.cursor = at;
        self.keep_cursor_on_text();
    }

    fn left_in_line(&mut self) {
        if self.cursor > self.content.line(self.cursor).start {
            self.cursor = self.content.previous(self.cursor);
        }
    }

    /// In NORMAL the cursor is on a character, unless its line is empty.
    fn keep_cursor_on_text(&mut self) {
        if self.mode == ComposerMode::Normal && self.cursor == self.content.line(self.cursor).end {
            self.left_in_line();
        }
    }

    /// Moves the cursor a row up or down. Past the first or last one, it recalls a message.
    fn go_vertically(&mut self, down: bool, context: &KeyContext<'_>) -> Option<ComposerAction> {
        let shown = self.rows(context.width, context.chips);
        let column = self.column.unwrap_or(shown.cursor_column);
        let row = if down {
            shown.rows.get(shown.cursor_row + 1)
        } else {
            shown.cursor_row.checked_sub(1).map(|at| &shown.rows[at])
        };
        let Some(row) = row else {
            return if down {
                self.recall_newer(context.history);
                None
            } else {
                self.recall_older(context.history)
            };
        };
        let mut at = row.at.start;
        let mut used = row.indent;
        for unit in &row.units {
            used += unit.shown.width();
            if used > column {
                break;
            }
            at = unit.at.end;
        }
        // The end of a row that the line goes on after is the start of the next.
        if at == row.at.end && !row.ends_line {
            at = self.content.previous(at);
        }
        self.go_to(at);
        self.column = Some(column);
        None
    }

    /// Shows the message of `history` before the one that shows, or its last one in the place of
    /// what was being written. If there is none, it asks for
    /// [`OlderMessages`](ComposerAction::OlderMessages).
    pub fn recall_older(&mut self, history: &[&str]) -> Option<ComposerAction> {
        let back = self.recalled.map_or(0, |back| back + 1);
        let Some(at) = history.len().checked_sub(back + 1) else {
            return Some(ComposerAction::OlderMessages);
        };
        if self.recalled.is_none() {
            self.save_for_undo();
            self.redo.clear();
        }
        self.show_recalled(back, history[at]);
        None
    }

    /// Shows the message after the one that shows, or after the last one what was being written.
    fn recall_newer(&mut self, history: &[&str]) {
        // The history may have got shorter.
        let newer = self.recalled.and_then(|back| back.checked_sub(1));
        let newer = newer.map(|back| back.min(history.len().saturating_sub(1)));
        let message = newer.and_then(|back| Some((back, history.iter().rev().nth(back)?)));
        if let Some((back, message)) = message {
            self.show_recalled(back, message);
        } else if self.recalled.is_some()
            && let Some(written) = self.undo.pop()
        {
            self.swap(written);
        }
    }

    fn show_recalled(&mut self, back: usize, message: &str) {
        self.content = Content::plain(message);
        self.go_to(self.content.len());
        self.recalled = Some(back);
    }

    /// The text in rows at most `width` columns wide. A row breaks between words, and a chip is
    /// in one row. A space that the row before it has no room for is one column past it.
    pub(crate) fn rows(&self, width: usize, chips: &Chips) -> ComposerRows<'_> {
        let width = width.max(1);
        let mut rows: Vec<ComposerRow<'_>> = Vec::new();
        let mut fence = None;
        let mut start = 0;
        let text = self.text_with_blank_chips();
        for line in text.split('\n') {
            let at = start..start + line.len();
            start = at.end + 1;
            let is_code = fence.is_some();
            fence = fence_after(fence, line);
            let hanging = if is_code {
                0
            } else {
                hanging_indent(line).min(width / 3)
            };
            let mut units = self.units(at.clone(), width - hanging, chips);
            let mut indent = 0;
            loop {
                let rest = units.split_off(end_of_row(&units, width - indent));
                let from = units.first().map_or(at.start, |unit| unit.at.start);
                rows.push(ComposerRow {
                    indent,
                    at: from..units.last().map_or(at.end, |unit| unit.at.end),
                    ends_line: rest.is_empty(),
                    units,
                });
                if rest.is_empty() {
                    break;
                }
                units = rest;
                indent = hanging;
            }
        }

        let has_cursor = |row: &ComposerRow<'_>| {
            self.cursor < row.at.end || self.cursor == row.at.end && row.ends_line
        };
        let cursor_row = rows.iter().position(has_cursor).unwrap_or(rows.len() - 1);
        let row = &rows[cursor_row];
        let before = row.units.iter().take_while(|it| it.at.start < self.cursor);
        let cursor_column = row.indent + before.map(|it| it.shown.width()).sum::<usize>();
        ComposerRows {
            rows,
            cursor_row,
            cursor_column,
        }
    }

    /// The characters and chips at `at`, with the chips cut to `room` columns.
    fn units(&self, at: Range<usize>, room: usize, chips: &Chips) -> Vec<Unit<'_>> {
        let mut units = Vec::new();
        let mut done = at.start;
        let own = self.content.chips.iter();
        let own = own.filter(|chip| at.start <= chip.at.start && chip.at.end <= at.end);
        for Placed { at: chip, kind, .. } in own {
            self.push_characters(&mut units, done..chip.start);
            let label = kind.label(&self.text()[chip.clone()], chips);
            units.push(Unit {
                at: chip.clone(),
                shown: truncate(&label, room).into(),
                chip: Some(*kind),
            });
            done = chip.end;
        }
        self.push_characters(&mut units, done..at.end);
        units
    }

    fn push_characters<'a>(&'a self, units: &mut Vec<Unit<'a>>, at: Range<usize>) {
        let characters = self.text()[at.clone()].grapheme_indices(true);
        units.extend(characters.map(|(from, character)| Unit {
            at: at.start + from..at.start + from + character.len(),
            shown: if character == "\t" { TAB } else { character }.into(),
            chip: None,
        }));
    }
}

impl ComposerFile {
    fn stored(&self) -> Option<&StoredAttachment> {
        match &self.state {
            FileState::Stored(attachment) => Some(attachment),
            FileState::Uploading(_) => None,
        }
    }
}

/// What the label of an image's chip starts with, before its number.
const IMAGE: &str = "Image";

/// A file's name as its chip's label has it, which ends at the first `]`.
fn label_name(name: &str) -> String {
    one_line(name).replace('[', "(").replace(']', ")")
}

/// Where `text` has the label `[name]`, or `[name 2]` with any number.
fn labels<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    text.match_indices('[').filter_map(move |(start, _)| {
        let rest = text[start + 1..].strip_prefix(name)?;
        let inside = &rest[..rest.find(']')?];
        let is_numbered = inside
            .strip_prefix(' ')
            .is_some_and(|number| number.parse::<u32>().is_ok());
        // An image's always has a number.
        let is_label = is_numbered || inside.is_empty() && name != IMAGE;
        is_label.then(|| start..start + 1 + name.len() + inside.len() + 1)
    })
}

/// The number of the next image's label in `text`.
fn next_image(text: &str) -> u32 {
    let numbers = labels(text, IMAGE).filter_map(|at| {
        let number = text[at].strip_suffix(']')?.rsplit(' ').next()?;
        number.parse::<u32>().ok()
    });
    numbers.max().unwrap_or(0).saturating_add(1)
}

fn starting_mode(preset: Preset) -> ComposerMode {
    match preset {
        Preset::Vim => ComposerMode::Insert,
        Preset::Emacs => ComposerMode::Emacs,
    }
}

/// How many of `units` go in a row `width` columns wide, which is at least one if there is one.
fn end_of_row(units: &[Unit<'_>], width: usize) -> usize {
    let is_space = |unit: &Unit<'_>| unit.shown.trim().is_empty() && unit.chip.is_none();
    let mut used = 0;
    let mut end = 0;
    // Where the row can break: after a space, and on both sides of a chip.
    let mut gap = 0;
    for (at, unit) in units.iter().enumerate() {
        if at > 0 && (is_space(&units[at - 1]) || units[at - 1].chip.or(unit.chip).is_some()) {
            gap = at;
        }
        used += unit.shown.width();
        if used > width && at > 0 {
            // A space isn't worth a row that starts with it, unless it is the last thing there is
            // and the cursor may be after it.
            if unit.shown == " " && unit.chip.is_none() && at + 1 < units.len() {
                return at + 1;
            }
            return if is_space(unit) || gap == 0 { at } else { gap };
        }
        end = at + 1;
    }
    end
}

/// The length of the list marker that `line` starts with, with its indentation and checkbox, and
/// the marker of the next item.
fn list_marker(line: &str) -> Option<(usize, String)> {
    let unindented = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - unindented.len()];
    let digits = unindented.len()
        - unindented
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    let (number, rest) = unindented.split_at(digits);
    let sign = rest.chars().next()?;
    let next = match number {
        "" => matches!(sign, '-' | '*' | '+').then(String::new)?,
        _ if !matches!(sign, '.' | ')') => return None,
        number => number.parse::<u64>().ok()?.checked_add(1)?.to_string(),
    };
    let item = rest[1..].strip_prefix(' ')?;
    // The space after a checkbox may not be typed yet.
    let mut boxes = ["[ ]", "[x]", "[X]"].into_iter();
    let after_box = boxes.find_map(|it| item.strip_prefix(it));
    let after_box = after_box.filter(|rest| rest.is_empty() || rest.starts_with(' '));
    let (text, next_box) = match after_box {
        Some(rest) => (rest.strip_prefix(' ').unwrap_or(rest), "[ ] "),
        None => (item, ""),
    };
    let length = line.len() - text.len();
    Some((length, format!("{indent}{next}{sign} {next_box}")))
}

/// How far the rows are indented that a line goes on in: to the text of its list item or quote.
fn hanging_indent(line: &str) -> usize {
    let marker = match list_marker(line) {
        Some((length, _)) => &line[..length],
        None if line.starts_with("> ") => "> ",
        None => "",
    };
    marker.replace('\t', TAB).width()
}

/// Byte ranges of known command, skill, and file tokens in `text` outside closed code spans.
pub(crate) fn chip_ranges(text: &str, known: &KnownChips) -> Vec<(Range<usize>, ChipKind)> {
    if known.is_empty() {
        return Vec::new();
    }
    let code = code_ranges(text, false);
    let mut found = Vec::new();
    let mut offset = 0;
    for piece in text.split_inclusive(char::is_whitespace) {
        let token = piece.trim_end_matches(char::is_whitespace);
        if !token.is_empty()
            && !in_ranges(&code, offset)
            && let Some(kind) = known.classify(token, offset == 0)
        {
            found.push((offset..offset + token.len(), kind));
        }
        offset += piece.len();
    }
    found
}

/// Rewrites known `$name` skill mentions outside closed code spans into `harness`'s own skill
/// syntax.
pub fn rewrite_skills(text: &str, harness: &str, skills: &BTreeSet<String>) -> String {
    if skills.is_empty() || !text.contains('$') {
        return text.to_owned();
    }
    let code = code_ranges(text, false);
    let mut out = String::with_capacity(text.len());
    let mut offset = 0;
    for piece in text.split_inclusive(char::is_whitespace) {
        let token = piece.trim_end_matches(char::is_whitespace);
        let tail = &piece[token.len()..];
        if let Some(name) = token.strip_prefix('$')
            && !in_ranges(&code, offset)
            && skills.contains(name)
        {
            match harness {
                "pi" => {
                    if name.starts_with("skill:") {
                        out.push('/');
                        out.push_str(name);
                    } else {
                        out.push_str("/skill:");
                        out.push_str(name);
                    }
                }
                "codex" => out.push_str(token),
                _ => {
                    out.push('/');
                    out.push_str(name);
                }
            }
        } else {
            out.push_str(token);
        }
        out.push_str(tail);
        offset += piece.len();
    }
    out
}

const MARKDOWN_OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_STRIKETHROUGH);

/// Byte ranges in `text` that lie inside a fenced or indented code block or an inline code span.
/// When `include_unclosed_backtick` is true, an unmatched backtick run on a line also hides the
/// remainder of that line so live typing never treats an unclosed code span as prose.
fn code_ranges(text: &str, include_unclosed_backtick: bool) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut code_block_start: Option<usize> = None;
    for (event, range) in Parser::new_ext(text, MARKDOWN_OPTIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code_block_start = Some(range.start),
            Event::End(TagEnd::CodeBlock) => {
                if let Some(start) = code_block_start.take() {
                    ranges.push(start..range.end);
                }
            }
            Event::Code(_) => ranges.push(range),
            _ => {}
        }
    }
    if let Some(start) = code_block_start {
        ranges.push(start..text.len());
    }
    if include_unclosed_backtick {
        let mut line_start = 0;
        for line in text.split('\n') {
            let line_end = line_start + line.len();
            if let Some(open) = unclosed_backtick_start(text, line_start..line_end, &ranges) {
                ranges.push(open..line_end);
            }
            line_start = line_end + 1;
        }
    }
    ranges
}

fn unclosed_backtick_start(
    text: &str,
    line: Range<usize>,
    closed: &[Range<usize>],
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut idx = line.start;
    while idx < line.end {
        if let Some(range) = closed
            .iter()
            .find(|range| range.start <= idx && idx < range.end)
        {
            idx = range.end;
            continue;
        }
        if bytes[idx] == b'`' {
            let mut backslashes = 0;
            let mut before = idx;
            while before > line.start && bytes[before - 1] == b'\\' {
                backslashes += 1;
                before -= 1;
            }
            if backslashes % 2 == 0 {
                return Some(idx);
            }
        }
        idx += 1;
    }
    None
}

fn in_ranges(ranges: &[Range<usize>], byte: usize) -> bool {
    ranges
        .iter()
        .any(|range| range.start <= byte && byte < range.end)
}

/// The fence of the code block that is open after `text`, where `open` was the one before it.
fn fence_after<'a>(open: Option<&'a str>, text: &'a str) -> Option<&'a str> {
    text.split('\n').fold(open, |open, line| {
        let line = line.trim();
        let rest = line.trim_start_matches(if line.starts_with('~') { '~' } else { '`' });
        let fence = &line[..line.len() - rest.len()];
        match open {
            Some(open) if rest.is_empty() && fence.starts_with(open) => None,
            Some(open) => Some(open),
            None => (fence.len() >= 3 && !rest.contains('`')).then_some(fence),
        }
    })
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::{Chip, ChipKind, Composer};
    use crate::config::Chips;
    use crate::keymap::Preset;

    fn composer(text: &str) -> Composer {
        Composer::with_text(Preset::Vim, text)
    }

    /// The rows at `width`, with the cursor as `|`.
    fn shown(composer: &Composer, width: usize) -> Vec<String> {
        let shown = composer.rows(width, &Chips::default());
        let rows = shown.rows.iter().map(|row| {
            let units = row.units.iter().map(|unit| &*unit.shown);
            " ".repeat(row.indent) + &units.collect::<String>()
        });
        let mut rows: Vec<String> = rows.collect();
        let row = &mut rows[shown.cursor_row];
        let mut ends = row.char_indices().map(|(at, _)| at).chain([row.len()]);
        let at = ends
            .rfind(|at| row[..*at].width() == shown.cursor_column)
            .expect("the cursor is between characters");
        row.insert(at, '|');
        rows
    }

    #[test]
    fn rows_break_between_words_and_know_where_the_cursor_is() {
        let mut composer = composer("abcdef\n日本");
        assert_eq!(shown(&composer, 4), ["abcd", "ef", "日本|"]);
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "ef", "日|本"]);
        composer.home();
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "ef|", "日本"]);
        composer.left();
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "|ef", "日本"]);
        assert_eq!(shown(&Composer::default(), 4), ["|"]);

        let mut words = self::composer("one two three");
        // The space that the first row has no room for is still in it.
        assert_eq!(shown(&words, 7), ["one two ", "three|"]);
        assert_eq!(shown(&words, 6), ["one ", "two ", "three|"]);
        words.home();
        assert_eq!(shown(&words, 7), ["|one two ", "three"]);
        // One that was just typed has the cursor after it.
        assert_eq!(shown(&self::composer("one "), 3), ["one", " |"]);
    }

    #[test]
    fn a_list_item_goes_on_under_its_text() {
        let long = "word word word";
        let shown = |line: &str| shown(&composer(&format!("{line}{long}")), 14);
        assert_eq!(shown("- "), ["- word word ", "  word|"]);
        assert_eq!(shown("1. "), ["1. word word ", "   word|"]);
        assert_eq!(shown("> "), ["> word word ", "  word|"]);
        // Never by more than a third of the width.
        assert_eq!(shown("- [ ] "), ["- [ ] word ", "    word word|"]);
        assert_eq!(shown("```\n- "), ["```", "- word word ", "word|"]);
    }

    #[test]
    fn a_chip_is_in_one_row() {
        let mut composer = composer("see ");
        composer.insert_chip(&Chip::new(ChipKind::File, "@src/render/composer.rs"));
        composer.insert(" now");
        assert_eq!(
            shown(&composer, 18),
            ["see ", " \u{f15b} composer.rs  ", "now|"]
        );
        // One that is wider than a row is cut, and still in one.
        assert_eq!(shown(&composer, 8), ["see ", " \u{f15b} comp… ", "now|"]);
    }

    #[test]
    fn a_chip_that_looks_like_a_marker_indents_nothing() {
        let shown = |before: &str, chip: &str, after: &str| {
            let mut composer = composer(before);
            composer.insert_chip(&Chip::new(ChipKind::File, chip));
            composer.insert(after);
            let chips = Chips {
                plain: true,
                ..Chips::default()
            };
            let rows = composer.rows(14, &chips).rows;
            rows.iter().map(|row| row.indent).collect::<Vec<_>>()
        };
        let long = "word word word";
        assert_eq!(shown("", "- ", long), [0, 0]);
        assert_eq!(shown("", "> ", long), [0, 0]);
        assert_eq!(shown("", "```", &format!("\n- {long}")), [0, 0, 2]);
        assert_eq!(shown("- ", "```", long), [0, 2]);
        // Nor does one that is a space go past the end of a row, as a space does.
        let mut composer = composer("word word word");
        composer.insert_chip(&Chip::new(ChipKind::File, " "));
        composer.insert("x");
        let chips = Chips {
            plain: true,
            ..Chips::default()
        };
        assert_eq!(composer.rows(14, &chips).rows[1].units.len(), 2);
    }

    #[test]
    fn a_character_of_several_code_points_is_deleted_whole() {
        let mut composer = Composer::default();
        // Terminals can send what an input method wrote one code point at a time.
        for c in "a👩‍👩‍👧e\u{301}".chars() {
            composer.insert(&c.to_string());
        }
        assert_eq!(shown(&composer, 10), ["a👩‍👩‍👧e\u{301}|"]);
        composer.backspace();
        assert_eq!(composer.text(), "a👩‍👩‍👧");
        composer.backspace();
        assert_eq!(composer.text(), "a");
    }

    #[test]
    fn restored_text_goes_before_what_was_written_since() {
        let mut composer = composer("new");
        composer.restore("old");
        composer.insert("er");
        assert_eq!(composer.text(), "old\nnewer");
        composer.take();
        composer.restore("old");
        assert_eq!(composer.text(), "old");
    }
}
