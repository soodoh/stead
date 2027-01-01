//! The Attachments' files: storing what clients upload and the images that tools return, deleting
//! what nothing uses any more, and giving a Harness the files of a message.
//!
//! Each file is named after the hash of its content, so the same content is stored once, whatever it
//! was called. Files that no row in the [database](crate::database::attachments) names are deleted
//! when Steady starts, and along with those that came due, so a crash between writing a file and its
//! row leaves nothing behind.

mod shrink;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use imagesize::{Compression, ImageType};
use rusqlite::Connection;
use sha2::{Digest as _, Sha256};
use stead_harness::{Attachment, Command, CommandBody, ContentBlock, Event, EventKind, ToolImage};
use stead_protocol::Timestamp;
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::request::{
    ErrorCode, MAX_ATTACHMENT_LEN, MAX_ATTACHMENT_NAME_LEN, MAX_MESSAGE_ATTACHMENTS, Outcome,
    RequestError, ResponseBody,
};
use stead_protocol::server::DedupeKey;
use stead_protocol::thread_log::{
    self as log, ContentRef, ImageDimensions, ItemId, ItemKind, StoredAttachment, ThreadId,
    ToolAttachment,
};

use crate::connections::Clock;
use crate::database::{Database, WriteTx, attachments, dedupe, thread_log};
use crate::harnesses::adapter::HarnessAdapter;
use crate::paths;
use crate::settings::atomic::{self, Access};
use crate::threads::stead_messages::is_note;
use crate::threads::{fresh_id, refuse};

/// How long a file is kept once nothing uses it.
const KEPT_UNUSED: Duration = Duration::from_secs(24 * 60 * 60);

/// How often Steady looks for files to delete, by default.
pub const DEFAULT_SWEEP_TICK: Duration = Duration::from_secs(60);

/// The most that a message with files in it may take up on its way to a Harness. The rest of the
/// holder's frame, which is as large as one of a client's, is for what goes around it.
const MAX_MESSAGE_WITH_FILES: usize = MAX_FRAME_LEN - 512 * 1024;

/// What a native attachment takes up apart from the file.
const AROUND_A_FILE: usize = 512;

/// The longest extension that a file keeps.
const MAX_EXTENSION_LEN: usize = 16;

/// The files of a database's Attachments.
pub struct AttachmentFiles {
    database: Arc<Database>,
    directory: PathBuf,
    /// Held while files are written or deleted, together with the rows that go with them.
    changing: Mutex<()>,
}

impl AttachmentFiles {
    /// The files that go with `database`. Their directory is made when the first is stored.
    pub fn new(database: Arc<Database>) -> rusqlite::Result<Self> {
        let directory = database.read(|connection| Ok(attachments::directory(connection)))?;
        Ok(Self {
            database,
            directory,
            changing: Mutex::default(),
        })
    }

    /// Answers an `attachment_upload`.
    pub fn upload(
        &self,
        key: DedupeKey,
        name: String,
        bytes: &[u8],
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        // A repeat on another connection waits here, and then finds the outcome.
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let recorded = self
            .database
            .write(move |tx| dedupe::current(tx, &key, now))?;
        if let Some(outcome) = recorded {
            return Ok(outcome);
        }
        let stored = match check(&name, bytes) {
            Some(refusal) => Err(refusal),
            None => self.store(&name, bytes)?,
        };
        self.database.write(move |tx| {
            dedupe::once(tx, &key, now, |tx| {
                let stored = match stored {
                    Ok(stored) => stored,
                    Err(refusal) => return Ok(Outcome::Error(refusal)),
                };
                let attachment = stored.add(tx, name, now)?;
                Ok(Outcome::Result(ResponseBody::AttachmentUploaded {
                    attachment,
                }))
            })
        })
    }

    /// Takes the images out of the tool results among `events` and stores them, so that the
    /// mapping of the events can refer to them. Nothing uses them until that is in a Thread's log.
    ///
    /// Storing the same images again, as after a restart before that, gives the same Attachments.
    pub fn store_tool_images<'a>(
        &self,
        events: impl IntoIterator<Item = &'a mut Event>,
        now: Timestamp,
    ) -> rusqlite::Result<ToolImages> {
        let mut stored = ToolImages::default();
        for (at, event) in events.into_iter().enumerate() {
            if let EventKind::ToolCallFinished { images, .. } = &mut event.kind
                && !images.is_empty()
            {
                let images = std::mem::take(images);
                let images = images.iter().map(|image| self.store_tool_image(image, now));
                stored.0.insert(at, images.collect::<Result<_, _>>()?);
            }
        }
        Ok(stored)
    }

    fn store_tool_image(
        &self,
        image: &ToolImage,
        now: Timestamp,
    ) -> rusqlite::Result<ToolAttachment> {
        let bytes = &image.data;
        let kind = Kind::of(bytes);
        let left_out = ToolAttachment::LeftOut {
            media_type: kind.media_type.to_owned(),
            size: kind.size,
        };
        if bytes.len() > MAX_ATTACHMENT_LEN {
            return Ok(left_out);
        }
        // The same image always has the same name, so it is one Attachment too.
        let name = match kind.extension {
            Some(extension) => format!("image.{extension}"),
            None => "image".to_owned(),
        };
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let Ok(stored) = self.store(&name, bytes)? else {
            return Ok(left_out);
        };
        let attachment = self.database.write(move |tx| stored.add(tx, name, now))?;
        Ok(ToolAttachment::Content(attachment))
    }

    /// Writes a file unless its content is there already.
    fn store(
        &self,
        name: &str,
        bytes: &[u8],
    ) -> rusqlite::Result<Result<StoredFile, RequestError>> {
        let kind = Kind::of(bytes);
        let sha256: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let known = self
            .database
            .read(|connection| attachments::file_with(connection, &sha256))?;
        let file = known.unwrap_or_else(|| match kind.extension.or_else(|| extension(name)) {
            Some(extension) => format!("{sha256}.{extension}"),
            None => sha256.clone(),
        });
        Ok(match write(&self.directory, &file, bytes) {
            Ok(()) => Ok(StoredFile { sha256, file, kind }),
            Err(error) => {
                tracing::error!(%error, "cannot store an Attachment");
                Err(RequestError {
                    code: ErrorCode::AttachmentStoreFailed,
                    message: format!("Steady couldn't store the file: {error}"),
                    details: None,
                })
            }
        })
    }

    /// Deletes what nothing has used for [a day](KEPT_UNUSED), if there is anything.
    fn sweep(&self, now: Timestamp) -> rusqlite::Result<()> {
        let kept = i64::try_from(KEPT_UNUSED.as_millis()).expect("a day fits");
        let Some(unused_since) = Timestamp::from_unix_millis(now.unix_millis() - kept) else {
            return Ok(());
        };
        if !self
            .database
            .read(|connection| attachments::any_due(connection, unused_since))?
        {
            return Ok(());
        }
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let deleted = self
            .database
            .write(move |tx| attachments::take_due(tx, unused_since))?;
        tracing::info!(deleted, "deleted Attachments that nothing used");
        self.delete_unknown()
    }

    /// Deletes the files that no Attachment has.
    fn clean_up(&self) -> rusqlite::Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        self.delete_unknown()
    }

    fn delete_unknown(&self) -> rusqlite::Result<()> {
        let known = self.database.read(attachments::files)?;
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                tracing::warn!(%error, "cannot look for Attachments to delete");
                return Ok(());
            }
        };
        for entry in entries.flatten() {
            let is_known = entry
                .file_name()
                .to_str()
                .is_some_and(|file| known.contains(file));
            if !is_known && let Err(error) = fs::remove_file(entry.path()) {
                tracing::warn!(%error, "cannot delete an Attachment's file");
            }
        }
        Ok(())
    }
}

/// A file that was written, and has no row yet.
struct StoredFile {
    /// The hash of its content.
    sha256: String,
    /// Its name in the store.
    file: String,
    kind: Kind,
}

impl StoredFile {
    /// Adds the Attachment that it is the file of.
    fn add(
        self,
        tx: &mut WriteTx<'_>,
        name: String,
        now: Timestamp,
    ) -> rusqlite::Result<StoredAttachment> {
        let attachment = StoredAttachment {
            content_ref: ContentRef::new(fresh_id(now)?.to_string()),
            name,
            media_type: self.kind.media_type.to_owned(),
            size: self.kind.size,
            dimensions: self.kind.dimensions,
        };
        attachments::add(tx, &attachment, &self.sha256, &self.file, now)
    }
}

/// What became of the images that the tool results among some events had.
#[derive(Clone, Debug, Default)]
pub struct ToolImages(BTreeMap<usize, Vec<ToolAttachment>>);

impl ToolImages {
    /// The images that the event at this place had.
    pub fn of(&self, at: usize) -> &[ToolAttachment] {
        self.0.get(&at).map_or(&[], Vec::as_slice)
    }
}

/// Deletes the files that nothing uses any more, as long as it is there.
pub struct Monitor {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts looking for files to delete, at once and then every `tick`.
    pub fn start(files: Arc<AttachmentFiles>, clock: Clock, tick: Duration) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("steady-attachments".to_owned())
            .spawn(move || {
                if let Err(error) = files.clean_up() {
                    tracing::error!(%error, "cannot tell which Attachments' files to delete");
                }
                loop {
                    if let Err(error) = files.sweep(clock()) {
                        tracing::error!(%error, "cannot delete unused Attachments");
                    }
                    if stopped.recv_timeout(tick) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answers an `attachment_path`.
pub fn answer_path(connection: &Connection, content_ref: &ContentRef) -> rusqlite::Result<Outcome> {
    let Some(path) = attachments::path(connection, content_ref)? else {
        return Ok(unknown(content_ref));
    };
    Ok(Outcome::Result(ResponseBody::AttachmentPath {
        path: path.to_string_lossy().into_owned(),
    }))
}

/// Why a message or a Draft can't have these files, whatever Steady stores.
pub(crate) fn check_refs(content_refs: &[ContentRef]) -> Option<RequestError> {
    (content_refs.len() > MAX_MESSAGE_ATTACHMENTS).then(|| RequestError {
        code: ErrorCode::InvalidAttachment,
        message: format!("a message can't have more than {MAX_MESSAGE_ATTACHMENTS} Attachments"),
        details: None,
    })
}

/// The Attachments that a request refers to, in its order, or the refusal when Steady doesn't have
/// one of them.
pub(crate) fn find(
    connection: &Connection,
    content_refs: &[ContentRef],
) -> rusqlite::Result<Result<Vec<StoredAttachment>, Outcome>> {
    let mut found = Vec::with_capacity(content_refs.len());
    for content_ref in content_refs {
        match attachments::get(connection, content_ref)? {
            Some(attachment) => found.push(attachment),
            None => return Ok(Err(unknown(content_ref))),
        }
    }
    Ok(Ok(found))
}

fn unknown(content_ref: &ContentRef) -> Outcome {
    refuse(
        ErrorCode::UnknownAttachment,
        &format!("there is no Attachment \"{content_ref}\"; upload the file again"),
    )
}

/// What a message to a Harness is made of: its text as it was typed, and then its files in order,
/// each by its path. [`embed`] later puts in the files themselves.
pub(crate) fn content(
    connection: &Connection,
    text: &str,
    files: &[StoredAttachment],
) -> rusqlite::Result<Vec<ContentBlock>> {
    let mut content = vec![ContentBlock::text(text)];
    for file in files {
        if let Some(path) = attachments::path(connection, &file.content_ref)? {
            let file = Attachment::path_with_media_type(path, &file.media_type);
            content.push(ContentBlock::attachment(file));
        }
    }
    Ok(content)
}

/// Where the files of a message are that Steady stores, in its order.
pub(crate) fn paths(
    connection: &Connection,
    files: &[log::Attachment],
) -> rusqlite::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for stored in files.iter().filter_map(log::Attachment::stored) {
        paths.extend(attachments::path(connection, &stored.content_ref)?);
    }
    Ok(paths)
}

/// A message that an adapter gave back, with its files as paths again. It had them as one Harness
/// takes them, and may go to another. `item_id` is the message's item in the log.
pub(crate) fn with_paths(
    connection: &Connection,
    thread_id: &ThreadId,
    item_id: &ItemId,
    mut command: Command,
) -> rusqlite::Result<Command> {
    let item = thread_log::item(connection, thread_id, item_id)?;
    if let Some(ItemKind::UserMessage {
        text, attachments, ..
    }) = item.map(|item| item.kind)
        && let CommandBody::Prompt { content } | CommandBody::Steer { content } = &mut command.body
    {
        let stored = attachments.iter().filter_map(log::Attachment::stored);
        let stored: Vec<_> = stored.cloned().collect();
        if !stored.is_empty() {
            let note = content.iter().find(|block| is_note(block)).cloned();
            *content = self::content(connection, &text, &stored)?;
            content.splice(0..0, note);
        }
    }
    Ok(command)
}

/// Whether [`embed`] could put a file into this command, which it can only tell once the adapter
/// [knows](stead_harness::Adapter::knows_native_attachments) what the Harness takes.
pub(crate) fn may_embed(command: &Command) -> bool {
    let content = match &command.body {
        CommandBody::Prompt { content } | CommandBody::Steer { content } => content,
        _ => return false,
    };
    content
        .iter()
        .any(|block| native_candidate(block).is_some())
}

/// Puts the images and PDFs of the messages among `commands` into them, as far as the Harness and
/// its model take them and they fit. Images are decoded, oriented, shrunk, and converted before
/// checking the message budget or handing them to the adapter; the stored original never changes.
/// Returns warning notices for images that couldn't be decoded (including unsupported formats) and
/// were left as paths.
pub(crate) fn embed(adapter: &HarnessAdapter, commands: &mut [Command]) -> Vec<String> {
    let mut notices = Vec::new();
    for command in commands {
        let content = match &mut command.body {
            CommandBody::Prompt { content } | CommandBody::Steer { content } => content,
            _ => continue,
        };
        if !content
            .iter()
            .any(|block| native_candidate(block).is_some())
        {
            continue;
        }
        let around = content.iter().map(encoded_len);
        let around = around.fold(0_usize, usize::saturating_add);
        let mut room = MAX_MESSAGE_WITH_FILES.saturating_sub(around);
        for block in content {
            let Some((path, media_type)) = native_candidate(block) else {
                continue;
            };
            match embed_file(adapter, path, media_type, room) {
                Ok(EmbedOutcome::Embedded(attachment, len)) => {
                    room -= len;
                    *block = ContentBlock::attachment(attachment);
                }
                Ok(EmbedOutcome::Notice(text)) => {
                    notices.push(text);
                }
                Ok(EmbedOutcome::LeaveAsPath) => {}
                Err(error) => {
                    tracing::warn!(%error, "cannot read an Attachment for a Harness");
                }
            }
        }
    }
    notices
}

enum EmbedOutcome {
    Embedded(Attachment, usize),
    Notice(String),
    LeaveAsPath,
}

fn embed_file(
    adapter: &HarnessAdapter,
    path: &Path,
    media_type: &str,
    room: usize,
) -> io::Result<EmbedOutcome> {
    if media_type.starts_with("image/") {
        if room <= AROUND_A_FILE || !adapter_takes_image(adapter, media_type) {
            return Ok(EmbedOutcome::LeaveAsPath);
        }
        let contents = if shrink::is_supported(media_type) {
            let Some(contents) = read_bounded(path, MAX_ATTACHMENT_LEN)? else {
                return Ok(EmbedOutcome::LeaveAsPath);
            };
            contents
        } else {
            Vec::new()
        };
        let shrunk = match shrink::shrink(media_type, contents) {
            Ok(shrunk) => shrunk,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "cannot decode an image Attachment");
                return Ok(EmbedOutcome::Notice(format!(
                    "Stead couldn't decode an attached image, so it sent the file's path instead ({error})."
                )));
            }
        };
        let len = estimated_encoded_len(shrunk.bytes.len());
        if len > room {
            return Ok(EmbedOutcome::LeaveAsPath);
        }
        return Ok(
            match adapter.native_attachment(shrunk.media_type, &shrunk.bytes) {
                Some(attachment) => EmbedOutcome::Embedded(attachment, len),
                None => EmbedOutcome::LeaveAsPath,
            },
        );
    }
    let size = usize::try_from(fs::metadata(path)?.len()).unwrap_or(usize::MAX);
    let len = estimated_encoded_len(size);
    // Nothing is read for a Harness that doesn't take this sort of file.
    if len > room || adapter.native_attachment(media_type, b"").is_none() {
        return Ok(EmbedOutcome::LeaveAsPath);
    }
    let contents = fs::read(path)?;
    Ok(match adapter.native_attachment(media_type, &contents) {
        Some(attachment) => EmbedOutcome::Embedded(attachment, len),
        None => EmbedOutcome::LeaveAsPath,
    })
}

fn adapter_takes_image(adapter: &HarnessAdapter, media_type: &str) -> bool {
    adapter.native_attachment(media_type, b"").is_some()
        || adapter.native_attachment("image/png", b"").is_some()
        || adapter.native_attachment("image/jpeg", b"").is_some()
}

fn estimated_encoded_len(size: usize) -> usize {
    size.div_ceil(3)
        .saturating_mul(4)
        .saturating_add(AROUND_A_FILE)
}

fn read_bounded(path: &Path, max_len: usize) -> io::Result<Option<Vec<u8>>> {
    let file = fs::File::open(path)?;
    let limit = u64::try_from(max_len).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > max_len {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// The file of a block, if it is an image or a PDF. Nothing else is put into a message itself.
fn native_candidate(block: &ContentBlock) -> Option<(&Path, &str)> {
    match block {
        ContentBlock::Attachment {
            attachment:
                Attachment::Path {
                    path,
                    media_type: Some(media_type),
                },
        } if media_type.starts_with("image/") || media_type == PDF => {
            Some((path, media_type.as_str()))
        }
        _ => None,
    }
}

/// About what a block takes up in a message, or more.
fn encoded_len(block: &ContentBlock) -> usize {
    serde_json::to_string(block).map_or(usize::MAX, |encoded| encoded.len())
}

const PDF: &str = "application/pdf";

/// What a file is, as its content says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Kind {
    media_type: &'static str,
    /// The usual extension of such a file, if its media type has one.
    extension: Option<&'static str>,
    size: u64,
    dimensions: Option<ImageDimensions>,
}

impl Kind {
    fn of(bytes: &[u8]) -> Self {
        let dimensions = dimensions(bytes);
        let (media_type, extension) = match imagesize::image_type(bytes) {
            Ok(ImageType::Png) => ("image/png", Some("png")),
            Ok(ImageType::Jpeg) => ("image/jpeg", Some("jpg")),
            Ok(ImageType::Gif) => ("image/gif", Some("gif")),
            Ok(ImageType::Webp) => ("image/webp", Some("webp")),
            Ok(ImageType::Tiff) => ("image/tiff", Some("tiff")),
            Ok(ImageType::Heif(Compression::Av1)) => ("image/avif", Some("avif")),
            Ok(ImageType::Heif(Compression::Hevc)) => ("image/heic", Some("heic")),
            // Its signature is only "BM", which a text can start with too.
            Ok(ImageType::Bmp) if is_bmp(bytes) => ("image/bmp", Some("bmp")),
            _ if bytes.starts_with(b"%PDF-") => (PDF, Some("pdf")),
            _ if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() => ("text/plain", None),
            _ => ("application/octet-stream", None),
        };
        Self {
            media_type,
            extension,
            size: bytes.len() as u64,
            dimensions: dimensions.filter(|_| media_type.starts_with("image/")),
        }
    }
}

fn dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let size = imagesize::blob_size(bytes).ok()?;
    Some(ImageDimensions {
        width: size.width.try_into().ok()?,
        height: size.height.try_into().ok()?,
    })
}

/// Whether a file that starts with "BM" goes on with one of the headers that a bitmap has.
fn is_bmp(bytes: &[u8]) -> bool {
    let header = bytes.get(14..18).map(|len| {
        let len: [u8; 4] = len.try_into().expect("it is 4 bytes");
        u32::from_le_bytes(len)
    });
    matches!(header, Some(12 | 16 | 40 | 52 | 56 | 64 | 108 | 124))
}

/// Why this can't be stored under this name, if it can't.
fn check(name: &str, bytes: &[u8]) -> Option<RequestError> {
    if bytes.len() > MAX_ATTACHMENT_LEN {
        return Some(RequestError {
            code: ErrorCode::AttachmentTooLarge,
            message: format!(
                "the file has {} bytes, and an Attachment can't have more than \
                 {MAX_ATTACHMENT_LEN} (10 MiB)",
                bytes.len()
            ),
            details: None,
        });
    }
    let is_name = !name.trim().is_empty()
        && name.len() <= MAX_ATTACHMENT_NAME_LEN
        && name != "."
        && name != ".."
        && !name.contains(|c: char| c == '/' || c.is_control());
    (!is_name).then(|| RequestError {
        code: ErrorCode::InvalidAttachment,
        message: format!(
            "an Attachment's name can't be blank, have a \"/\" or a control character, or be \
             longer than {MAX_ATTACHMENT_NAME_LEN} bytes"
        ),
        details: None,
    })
}

/// The extension in a file's name, if it is an ordinary one.
fn extension(name: &str) -> Option<&str> {
    let extension = Path::new(name).extension()?.to_str()?;
    let is_ordinary = extension.len() <= MAX_EXTENSION_LEN
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_ordinary.then_some(extension)
}

/// Writes a file in one step, unless one of its size is there: its name says what is in it. Nobody
/// may write to it afterwards, because other messages can have the same one.
fn write(directory: &Path, file: &str, bytes: &[u8]) -> io::Result<()> {
    let path = directory.join(file);
    if fs::metadata(&path).is_ok_and(|there| there.len() == bytes.len() as u64) {
        return Ok(());
    }
    paths::ensure_private_dir(directory)?;
    atomic::prepare(&path, bytes, Access::Mode(0o400))?.put_in_place()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_what_its_content_says() {
        let kind = |bytes: &[u8]| {
            let kind = Kind::of(bytes);
            let dimensions = kind.dimensions.map(|it| (it.width, it.height));
            (kind.media_type, dimensions)
        };
        let mut bmp = b"BM".to_vec();
        bmp.extend([0; 12]);
        for field in [40_u32, 7, 5] {
            bmp.extend(field.to_le_bytes());
        }
        bmp.extend([0; 28]);
        assert_eq!(kind(&bmp), ("image/bmp", Some((7, 5))));
        assert_eq!(
            kind(b"GIF89a\x03\x00\x02\x00\x00\x00\x00"),
            ("image/gif", Some((3, 2)))
        );
        assert_eq!(
            kind(b"BMW makes cars, and they are fast."),
            ("text/plain", None)
        );
        assert_eq!(kind(b"%PDF-1.7\n\xe2\xe3"), ("application/pdf", None));
        assert_eq!(kind("h\u{e9}llo".as_bytes()), ("text/plain", None));
        assert_eq!(kind(b""), ("text/plain", None));
        assert_eq!(
            kind(b"PK\x03\x04\x00\x00"),
            ("application/octet-stream", None)
        );
        // The signature alone.
        assert_eq!(kind(b"\x89PNG\r\n\x1a\n\0\0\0\0"), ("image/png", None));
    }

    #[test]
    fn only_an_ordinary_extension_is_kept() {
        assert_eq!(extension("notes.tar.gz"), Some("gz"));
        for name in [
            "Makefile",
            ".env",
            "a.b c",
            "a.\u{e9}",
            "a.aaaaaaaaaaaaaaaaa",
        ] {
            assert_eq!(extension(name), None, "{name}");
        }
    }
}
