//! Attaching files: from the clipboard, from paths that are pasted, with `@` and with "Attach
//! file…". Each is [uploaded](RequestBody::AttachmentUpload) at once, and has a chip in the
//! composer that stands for it.
//!
//! The app reads neither the clipboard nor any file: it asks with [`Effect::ReadClipboard`],
//! [`Effect::ReadFiles`] and [`Effect::ListFiles`], and is told what they found.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use stead_client::RequestId;
use stead_protocol::request::{
    MAX_ATTACHMENT_LEN, MAX_ATTACHMENT_NAME_LEN, MAX_MESSAGE_ATTACHMENTS, Outcome, RequestBody,
    ResponseBody,
};

use super::popup::{Choice, PickerKind, Popup};
use super::{App, Effect, Focus};
use crate::clipboard::Clipped;
use crate::composer::{Composer, FileId, NewFile};
use crate::text::{one_line, printable};
use crate::tui::expand_home;

/// How much of a paste is looked at for paths.
const MAX_PATHS_LEN: usize = 16 * 1024;

/// What is suggested where the clipboard has nothing to give and `stead` runs over SSH, since the
/// clipboard is that of the machine at the other end.
const OVER_SSH: &str = "Over SSH, copy the file to the machine that stead runs on, and paste its \
                        path.";

/// A file of the machine that `stead` runs on, as it was read to be attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFile {
    /// Its name, without the directory.
    pub name: String,
    /// What its content says it is.
    pub media: Media,
    /// How many bytes it has.
    pub size: u64,
    /// Its content, unless it is too large to attach.
    pub bytes: Vec<u8>,
}

/// What a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    /// A picture.
    Image,
    /// A PDF.
    Pdf,
    /// Anything else.
    Other,
}

/// A file or directory that "Attach file…" can complete a path with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathEntry {
    /// Its name.
    pub name: String,
    /// Whether it is a directory.
    pub is_dir: bool,
}

/// What the directory that a path is typed in has, for "Attach file…".
#[derive(Clone, Debug)]
pub(crate) struct Listing {
    directory: PathBuf,
    /// What is in it, or why that can't be told.
    pub(crate) entries: Result<Vec<PathEntry>, String>,
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            directory: PathBuf::new(),
            entries: Ok(Vec::new()),
        }
    }
}

/// What waits for the files that were asked for.
#[derive(Debug)]
enum Reading {
    /// The paste that is at `at` in the composer may be nothing but paths, each of which is where
    /// its choice says.
    Pasted {
        at: Range<usize>,
        pasted: String,
        choices: Vec<Vec<Range<usize>>>,
    },
    /// The chip of the `@` mention that starts at `at`.
    Mention { at: usize },
    /// The path that was given to "Attach file…".
    Chosen,
}

/// What is on its way for attaching files.
#[derive(Debug, Default)]
pub(super) struct Attaching {
    /// The effects to carry out after the input.
    pub(super) queued: Vec<Effect>,
    readings: BTreeMap<u64, Reading>,
    next_reading: u64,
    /// The uploads whose requests have no id yet.
    unsent: Vec<(RequestBody, FileId)>,
    uploads: BTreeMap<RequestId, FileId>,
    pub(crate) listing: Listing,
}

/// A paste's words that may be paths, with where each one is.
type Words = Vec<(Range<usize>, String)>;

impl App {
    /// Why the composer that has the focus takes no files, if it doesn't.
    fn attach_refusal(&self) -> Option<&'static str> {
        if self.view().open_subagent().is_some() {
            Some("A message to a Subagent takes no attachments")
        } else if self.is_answering_question() {
            Some("An answer to a question takes no attachments yet")
        } else {
            None
        }
    }

    /// Says why nothing more can be attached, or returns that `more` files can be.
    fn has_room_for(&mut self, more: usize) -> bool {
        let has_room = self.shown_composer().file_count() + more <= MAX_MESSAGE_ATTACHMENTS;
        if !has_room {
            self.fail(format!(
                "A message can't have more than {MAX_MESSAGE_ATTACHMENTS} attachments"
            ));
        }
        has_room
    }

    /// Whether `file` is small enough to attach. Says so if it isn't.
    fn fits(&mut self, file: &LocalFile) -> bool {
        let fits = file.size <= MAX_ATTACHMENT_LEN as u64;
        if !fits {
            let name = one_line(&file.name);
            let size = tenths_of_mib(file.size);
            self.fail(format!(
                "{name} is {size} MiB, and an attachment can be 10 MiB at most"
            ));
        }
        fits
    }

    /// Asks for the clipboard to be read into the composer that has the focus.
    pub(super) fn ask_clipboard(&mut self) -> Vec<Effect> {
        if self.focus != Focus::Composer || self.is_question_composer_locked() {
            return Vec::new();
        }
        vec![Effect::ReadClipboard]
    }

    /// Takes what an [`Effect::ReadClipboard`] found, or why the clipboard can't be read.
    pub fn clipboard_read(&mut self, read: Result<Clipped, String>) -> Vec<Effect> {
        match read {
            Err(why) => {
                let why = one_line(&why);
                self.explain_clipboard(&format!("The clipboard can't be read: {why}."));
            }
            Ok(Clipped::Empty) => {
                let nothing = "The clipboard has no image or text.";
                if self.is_ssh {
                    self.explain_clipboard(nothing);
                } else {
                    self.inform(nothing.to_owned());
                }
            }
            Ok(Clipped::Text(text)) => {
                if !self.paste_in_question(&text) && self.focus == Focus::Composer {
                    self.paste_in_composer(&text);
                }
            }
            Ok(Clipped::Image { extension, bytes }) => self.attach_image(extension, bytes),
        }
        self.after_attaching()
    }

    /// Says why the clipboard gave nothing, and over SSH what to do instead.
    fn explain_clipboard(&mut self, why: &str) {
        let text = if self.is_ssh {
            format!("{why} {OVER_SSH}")
        } else {
            why.to_owned()
        };
        self.explain("Clipboard", text);
    }

    /// Attaches the image that was on the clipboard, at the cursor.
    fn attach_image(&mut self, extension: &str, bytes: Vec<u8>) {
        if let Some(why) = self.attach_refusal() {
            return self.inform(why.to_owned());
        }
        if bytes.len() > MAX_ATTACHMENT_LEN {
            return self.fail("The clipboard's image is over 10 MiB, too large to attach".into());
        }
        if !self.has_room_for(1) {
            return;
        }
        let name = self.shown_composer().next_image_name(extension);
        let is_image = true;
        let (id, _) = self.composer_mut().insert_file(&NewFile {
            name: name.clone(),
            is_image,
        });
        self.upload(id, name, bytes);
    }

    /// Inserts pasted text, and looks for the paths that it may be nothing but.
    pub(super) fn paste_in_composer(&mut self, text: &str) {
        let at = self.composer_mut().paste(text);
        if self.attach_refusal().is_some() {
            return;
        }
        let pasted = self.shown_composer().text()[at.clone()].to_owned();
        let (choices, paths): (Vec<_>, Vec<_>) = path_choices(&pasted)
            .into_iter()
            .map(|words| {
                let (places, words): (Vec<_>, Vec<_>) = words.into_iter().unzip();
                let paths = words.iter().map(|word| self.local_path(word));
                (places, paths.collect::<Vec<_>>())
            })
            .unzip();
        if !paths.is_empty() {
            let reading = Reading::Pasted {
                at,
                pasted,
                choices,
            };
            self.read(reading, paths);
        }
    }

    /// Attaches the file of the `@` mention of `path` whose chip starts at `at`, if it is an
    /// image.
    pub(super) fn attach_mention(&mut self, at: usize, path: &str) {
        if self.attach_refusal().is_none() {
            let path = self.local_path(path);
            self.read(Reading::Mention { at }, vec![vec![path]]);
        }
    }

    /// `path` as one of this machine: from the home directory after `~`, and else from the open
    /// Thread's directory if it is relative.
    fn local_path(&self, path: &str) -> PathBuf {
        let path = expand_home(path, self.home.as_deref());
        if path.is_absolute() {
            return path;
        }
        let thread = self.thread.as_ref();
        let cwd = thread.map(|thread| self.thread_image_cwd(&thread.id));
        Path::new(cwd.as_deref().unwrap_or(&self.cwd)).join(path)
    }

    fn read(&mut self, reading: Reading, choices: Vec<Vec<PathBuf>>) {
        let id = self.attaching.next_reading;
        self.attaching.next_reading += 1;
        self.attaching.readings.insert(id, reading);
        let read = Effect::ReadFiles { id, choices };
        self.attaching.queued.push(read);
    }

    /// Takes what an [`Effect::ReadFiles`] found: the files of the choice that it read, or why
    /// each can't be.
    pub fn files_read(
        &mut self,
        id: u64,
        choice: usize,
        files: Vec<Result<LocalFile, String>>,
    ) -> Vec<Effect> {
        match self.attaching.readings.remove(&id) {
            Some(Reading::Pasted {
                at,
                pasted,
                mut choices,
            }) => {
                let text = self.shown_composer().text().get(at.clone());
                if choice < choices.len() && text == Some(&pasted) {
                    self.attach_pasted(at, choices.swap_remove(choice), files);
                }
            }
            Some(Reading::Mention { at }) => {
                if let Some(Ok(file)) = files.into_iter().next()
                    && file.media == Media::Image
                    && self.fits(&file)
                    && self.has_room_for(1)
                {
                    let name = upload_name(&file.name);
                    if let Some(id) = self.composer_mut().attach_to_chip(at, &name) {
                        self.upload(id, name, file.bytes);
                    }
                }
            }
            Some(Reading::Chosen) => {
                if let Some(file) = files.into_iter().next() {
                    self.attach_chosen(file);
                }
            }
            None => return Vec::new(),
        }
        self.after_attaching()
    }

    /// Turns the paths of a paste into chips, if each is an image or a PDF. One that is too large
    /// stays as text.
    fn attach_pasted(
        &mut self,
        within: Range<usize>,
        places: Vec<Range<usize>>,
        files: Vec<Result<LocalFile, String>>,
    ) {
        let Ok(files) = files.into_iter().collect::<Result<Vec<_>, _>>() else {
            return;
        };
        let is_wanted = |file: &LocalFile| file.media != Media::Other;
        if files.len() != places.len() || !files.iter().all(is_wanted) {
            return;
        }
        let mut parts = Vec::new();
        let mut contents = Vec::new();
        for (place, file) in places.into_iter().zip(files) {
            if self.fits(&file) {
                let name = upload_name(&file.name);
                let is_image = file.media == Media::Image;
                parts.push((
                    place,
                    NewFile {
                        name: name.clone(),
                        is_image,
                    },
                ));
                contents.push((name, file.bytes));
            }
        }
        if parts.is_empty() || !self.has_room_for(parts.len()) {
            return;
        }
        let ids = self.composer_mut().replace_with_files(within, &parts);
        for (id, (name, bytes)) in ids.into_iter().zip(contents) {
            self.upload(id, name, bytes);
        }
    }

    /// Attaches the file that "Attach file…" was given, of whatever type.
    fn attach_chosen(&mut self, file: Result<LocalFile, String>) {
        let file = match file {
            Ok(file) => file,
            Err(why) => return self.fail(one_line(&why)),
        };
        if let Some(why) = self.attach_refusal() {
            return self.inform(why.to_owned());
        }
        if !self.fits(&file) || !self.has_room_for(1) {
            return;
        }
        let name = upload_name(&file.name);
        let is_image = file.media == Media::Image;
        let (id, _) = self.composer_mut().insert_file(&NewFile {
            name: name.clone(),
            is_image,
        });
        self.upload(id, name, file.bytes);
    }

    fn upload(&mut self, id: FileId, name: String, bytes: Vec<u8>) {
        let body = RequestBody::AttachmentUpload { name, bytes };
        self.attaching.unsent.push((body.clone(), id));
        self.attaching.queued.push(Effect::Request(body));
    }

    /// Records the id that an upload was sent under.
    pub(super) fn upload_requested(&mut self, id: RequestId, body: &RequestBody) {
        if !matches!(body, RequestBody::AttachmentUpload { .. }) {
            return;
        }
        let unsent = &mut self.attaching.unsent;
        if let Some(at) = unsent.iter().position(|(sent, _)| sent == body) {
            let (_, file) = unsent.remove(at);
            self.attaching.uploads.insert(id, file);
        }
    }

    /// Takes Steady's answer to the upload of the file with this name.
    pub(super) fn uploaded(&mut self, request_id: RequestId, name: &str, outcome: Outcome) {
        let Some(id) = self.attaching.uploads.remove(&request_id) else {
            return;
        };
        match outcome {
            Outcome::Result(ResponseBody::AttachmentUploaded { attachment }) => {
                // It may have gone with its composer to another place meanwhile.
                self.composers_mut()
                    .any(|composer| composer.stored(id, attachment.clone()));
            }
            Outcome::Error(error) => {
                self.composers_mut()
                    .any(|composer| composer.forget_upload(id));
                let name = one_line(name);
                self.fail(format!("{name} isn't attached: {}", error.message));
            }
            Outcome::Result(_) => {}
        }
    }

    /// Every composer that can have files.
    fn composers_mut(&mut self) -> impl Iterator<Item = &mut Composer> {
        [&mut self.composer, &mut self.kept]
            .into_iter()
            .chain(self.composers.values_mut())
            .chain(self.new_composers.values_mut())
            .chain(self.pending_messages.composer_mut())
    }

    /// Says that a message waits for a file that is on its way, if one is.
    pub(super) fn waits_for_upload(&mut self) -> bool {
        let Some(name) = self.shown_composer().uploading().map(one_line) else {
            return false;
        };
        self.inform(format!("Still attaching {name}; send it again in a moment"));
        true
    }

    /// What is to be done once files or the clipboard have come, which no key brought.
    fn after_attaching(&mut self) -> Vec<Effect> {
        self.changed = true;
        self.since_typed = Duration::ZERO;
        self.clamp_scroll();
        let mut effects = std::mem::take(&mut self.attaching.queued);
        effects.extend(self.sync_popover());
        effects
    }

    /// Opens the file of the chip that the cursor is on.
    pub(super) fn open_chip(&mut self) -> Vec<Effect> {
        let composer = self.shown_composer();
        match composer.file_at(composer.cursor()) {
            Some(file) => {
                let target = super::FileTarget::Stored(file.content_ref.clone());
                vec![self.open_file(target)]
            }
            None => {
                self.inform("There is no attachment under the cursor".to_owned());
                Vec::new()
            }
        }
    }

    /// "Attach file…": asks for a path of this machine.
    pub(super) fn ask_attach_file(&mut self) -> Vec<Effect> {
        if self.thread.is_none() && self.awaited.is_none() {
            self.inform("Open a Thread to attach a file to".to_owned());
            return Vec::new();
        }
        if let Some(why) = self.attach_refusal() {
            self.inform(why.to_owned());
            return Vec::new();
        }
        self.attaching.listing = Listing::default();
        self.open_picker(PickerKind::Attach);
        self.sync_palette_query()
    }

    /// Asks for what is in the directory of the path that is typed, unless that is known.
    pub(super) fn sync_listing(&mut self, typed: &str) -> Vec<Effect> {
        let (directory, _) = split_path(typed);
        let directory = self.local_path(if directory.is_empty() { "." } else { directory });
        let listing = &mut self.attaching.listing;
        if listing.directory == directory {
            return Vec::new();
        }
        listing.directory.clone_from(&directory);
        listing.entries = Ok(Vec::new());
        vec![Effect::ListFiles(directory)]
    }

    /// Takes what an [`Effect::ListFiles`] found.
    pub fn files_listed(&mut self, directory: &Path, entries: Result<Vec<PathEntry>, String>) {
        if self.attaching.listing.directory == directory {
            self.attaching.listing.entries = entries;
            self.changed = true;
        }
    }

    /// The path of the row at `index` of "Attach file…", as it is typed.
    fn completion(&self, index: usize) -> Option<(String, bool)> {
        let Some(Popup::Picker { query, .. }) = &self.popup else {
            return None;
        };
        let entry = self.attaching.listing.entries.as_ref().ok()?.get(index)?;
        let (directory, _) = split_path(query);
        let end = if entry.is_dir { "/" } else { "" };
        Some((format!("{directory}{}{end}", entry.name), entry.is_dir))
    }

    /// Puts `path` in the place of what is typed in "Attach file…".
    fn type_path(&mut self, path: String) -> Vec<Effect> {
        if let Some(Popup::Picker {
            query, selected, ..
        }) = &mut self.popup
        {
            *query = path;
            *selected = None;
        }
        self.sync_palette_query()
    }

    /// `Tab` in "Attach file…": completes the path with the selected row.
    pub(super) fn complete_path(&mut self) -> Vec<Effect> {
        let Some(Popup::Picker {
            kind,
            query,
            selected,
        }) = &self.popup
        else {
            return Vec::new();
        };
        let choices = self.view().choices(*kind, query);
        let at = super::ViewState::chosen(&choices, selected.as_ref());
        let Some(Choice::PathEntry(index)) = choices.get(at) else {
            return Vec::new();
        };
        match self.completion(*index) {
            Some((path, _)) => self.type_path(path),
            None => Vec::new(),
        }
    }

    /// Chooses a row of "Attach file…": a directory is gone into, and a file is attached.
    pub(super) fn choose_path(&mut self, index: usize) -> Vec<Effect> {
        match self.completion(index) {
            Some((path, true)) => self.type_path(path),
            Some((path, false)) => self.attach_path(&path),
            None => Vec::new(),
        }
    }

    /// Closes "Attach file…", and attaches the file at the path that is typed.
    pub(super) fn attach_path(&mut self, typed: &str) -> Vec<Effect> {
        if typed.trim().is_empty() {
            return Vec::new();
        }
        let path = self.local_path(typed);
        self.close_popup();
        self.set_focus(Focus::Composer);
        self.read(Reading::Chosen, vec![vec![path]]);
        Vec::new()
    }
}

/// A typed path as its directory, with the `/` that ends it, and the name that is begun.
pub(crate) fn split_path(typed: &str) -> (&str, &str) {
    typed.split_at(typed.rfind('/').map_or(0, |slash| slash + 1))
}

/// The one path that `pasted` is, as a terminal writes a dropped file.
pub(super) fn single_path(pasted: &str) -> Option<String> {
    let mut words = words(pasted)?;
    match words.len() {
        1 => words.pop().map(|(_, word)| word),
        _ => None,
    }
}

/// The paths that `pasted` may be nothing but: all of it as one, or its words.
fn path_choices(pasted: &str) -> Vec<Words> {
    if pasted.len() > MAX_PATHS_LEN {
        return Vec::new();
    }
    let trimmed = pasted.trim();
    let words = words(pasted).filter(|words| words.len() <= MAX_MESSAGE_ATTACHMENTS);
    let words = words.filter(|words| !words.is_empty());
    // Some terminals write a path with its spaces as they are.
    let start = pasted.len() - pasted.trim_start().len();
    let whole = (!trimmed.is_empty() && !trimmed.contains('\n'))
        .then(|| file_url(trimmed))
        .flatten()
        .map(|path| vec![(start..start + trimmed.len(), path)])
        .filter(|whole| words.as_ref() != Some(whole));
    whole.into_iter().chain(words).collect()
}

/// The words of `text` as a shell takes them, with quotes and backslashes, and where each is.
/// `None` if a quote isn't closed.
fn words(text: &str) -> Option<Words> {
    let mut words = Vec::new();
    let mut characters = text.char_indices().peekable();
    while let Some((start, first)) = characters.peek().copied() {
        if first.is_whitespace() {
            characters.next();
            continue;
        }
        let mut word = String::new();
        let mut quote = None;
        let mut end = text.len();
        while let Some((at, c)) = characters.peek().copied() {
            if quote.is_none() && c.is_whitespace() {
                end = at;
                break;
            }
            characters.next();
            match (quote, c) {
                (None, '\'' | '"') => quote = Some(c),
                (Some(open), c) if c == open => quote = None,
                (None, '\\') => word.push(characters.next()?.1),
                (Some('"'), '\\') => {
                    let next = characters.next_if(|(_, next)| matches!(next, '"' | '\\'));
                    word.push(next.map_or('\\', |(_, next)| next));
                }
                (_, c) => word.push(c),
            }
        }
        if quote.is_some() {
            return None;
        }
        words.push((start..end, file_url(&word)?));
    }
    Some(words)
}

/// The path of a `file:` address, or `word` itself if it is none. `None` if it names no path.
fn file_url(word: &str) -> Option<String> {
    let Some(rest) = word.strip_prefix("file://") else {
        return Some(word.to_owned());
    };
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.bytes();
    while let Some(byte) = rest.next() {
        bytes.push(if byte == b'%' {
            let mut digit = || char::from(rest.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            byte
        });
    }
    String::from_utf8(bytes).ok()
}

/// A file's name as Steady takes it.
fn upload_name(name: &str) -> String {
    let mut name = printable(name).replace(['\n', '\t', '/'], " ");
    let mut end = name.len().min(MAX_ATTACHMENT_NAME_LEN);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    match name.trim() {
        "" | "." | ".." => "file".to_owned(),
        _ => name,
    }
}

/// `bytes` in MiB with one decimal, rounded up, so that what is over a limit shows as over it.
fn tenths_of_mib(bytes: u64) -> String {
    let tenths = (bytes.saturating_mul(10)).div_ceil(1024 * 1024);
    format!("{}.{}", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::{path_choices, upload_name};

    fn paths(pasted: &str) -> Vec<Vec<String>> {
        let choices = path_choices(pasted).into_iter();
        choices
            .map(|words| words.into_iter().map(|(_, word)| word).collect())
            .collect()
    }

    #[test]
    fn a_paste_is_read_as_terminals_write_dropped_files() {
        assert_eq!(paths("/tmp/a.png"), [["/tmp/a.png"]]);
        assert_eq!(
            paths("/tmp/My\\ Shot.png "),
            [vec!["/tmp/My\\ Shot.png"], vec!["/tmp/My Shot.png"]]
        );
        assert_eq!(
            paths("'/tmp/My Shot.png' \"/tmp/b \\\"2\\\".pdf\""),
            [
                vec!["'/tmp/My Shot.png' \"/tmp/b \\\"2\\\".pdf\""],
                vec!["/tmp/My Shot.png", "/tmp/b \"2\".pdf"]
            ]
        );
        // Not quoted at all.
        assert_eq!(paths("/tmp/it's here.png"), [["/tmp/it's here.png"]]);
        assert_eq!(
            paths("file:///tmp/My%20Shot.png\nfile://localhost/tmp/b.pdf\n"),
            [["/tmp/My Shot.png", "/tmp/b.pdf"]]
        );
        assert!(paths("  ").is_empty());
    }

    #[test]
    fn a_name_is_one_that_steady_takes() {
        assert_eq!(upload_name("a\tb.png"), "a b.png");
        assert_eq!(upload_name(".."), "file");
        assert_eq!(upload_name(&"é".repeat(200)), "é".repeat(127));
    }
}
