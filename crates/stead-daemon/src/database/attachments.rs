//! The Attachments that Steady stores, and what uses each. The files themselves are in a directory
//! [beside the database](directory), and [`crate::attachments`] writes and deletes them.
//!
//! Files with the same content are one file, under several rows if they were uploaded with different
//! names. A row that nothing uses says since when, and [`take_due`] deletes it once that is long
//! enough ago.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{ContentRef, ImageDimensions, StoredAttachment, ThreadId};

use super::WriteTx;
use super::thread_log::{from_sql, to_sql};

/// The directory that the files are in, in the database's own.
pub const DIRECTORY: &str = "attachments";

/// What of a Thread uses an Attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsedBy {
    /// Its log, for as long as the Thread is there.
    Log,
    /// Its Draft.
    Draft,
    /// Its queue.
    Queue,
}

impl UsedBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Draft => "draft",
            Self::Queue => "queue",
        }
    }
}

/// Where the files of this database's Attachments are.
pub fn directory(connection: &Connection) -> PathBuf {
    let database = Path::new(connection.path().unwrap_or_default());
    database.with_file_name(DIRECTORY)
}

/// The Attachment with this id, if there is one.
pub fn get(
    connection: &Connection,
    content_ref: &ContentRef,
) -> rusqlite::Result<Option<StoredAttachment>> {
    connection
        .prepare_cached(
            "SELECT id, name, media_type, size, width, height FROM attachments WHERE id = ?1",
        )?
        .query_row([content_ref.as_str()], decode)
        .optional()
}

/// Where the file of the Attachment with this id is, if there is one.
pub fn path(
    connection: &Connection,
    content_ref: &ContentRef,
) -> rusqlite::Result<Option<PathBuf>> {
    let file = connection
        .prepare_cached("SELECT file FROM attachments WHERE id = ?1")?
        .query_row([content_ref.as_str()], |row| row.get::<_, String>(0))
        .optional()?;
    Ok(file.map(|file| directory(connection).join(file)))
}

/// The name of the file that has the content with this hash, if there is one.
pub fn file_with(connection: &Connection, sha256: &str) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached("SELECT file FROM attachments WHERE sha256 = ?1 LIMIT 1")?
        .query_row([sha256], |row| row.get(0))
        .optional()
}

/// The names of all the files.
pub fn files(connection: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    connection
        .prepare_cached("SELECT DISTINCT file FROM attachments")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// Adds an Attachment that nothing uses yet, whose content has the hash `sha256` and is in `file`.
/// When the same content was uploaded with the same name before, that one is returned instead, and
/// is kept as long as a new one.
pub fn add(
    tx: &mut WriteTx<'_>,
    attachment: &StoredAttachment,
    sha256: &str,
    file: &str,
    now: Timestamp,
) -> rusqlite::Result<StoredAttachment> {
    let size = attachment.dimensions;
    tx.prepare_cached(
        "INSERT INTO attachments
             (id, name, sha256, file, media_type, size, width, height, unused_since)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (sha256, name) DO UPDATE SET unused_since = excluded.unused_since
         WHERE unused_since IS NOT NULL",
    )?
    .execute(params![
        attachment.content_ref.as_str(),
        attachment.name,
        sha256,
        file,
        attachment.media_type,
        to_sql(attachment.size),
        size.map(|size| size.width),
        size.map(|size| size.height),
        now.unix_millis(),
    ])?;
    tx.prepare_cached(
        "SELECT id, name, media_type, size, width, height FROM attachments
         WHERE sha256 = ?1 AND name = ?2",
    )?
    .query_row([sha256, &attachment.name], decode)
}

/// Records that a Thread's log uses these from now on.
pub fn add_to_log(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    content_refs: &[&ContentRef],
) -> rusqlite::Result<()> {
    for content_ref in content_refs {
        add_use(tx, thread_id, UsedBy::Log, content_ref)?;
    }
    Ok(())
}

/// Records that these are the ones that a Thread's Draft or queue uses now.
pub fn set_uses<'a>(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    used_by: UsedBy,
    content_refs: impl IntoIterator<Item = &'a ContentRef>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let before: Vec<String> = tx
        .prepare_cached(
            "DELETE FROM attachment_uses WHERE thread_id = ?1 AND used_by = ?2
             RETURNING attachment_id",
        )?
        .query_map([thread_id.as_str(), used_by.as_str()], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for content_ref in content_refs {
        add_use(tx, thread_id, used_by, content_ref)?;
    }
    note_unused(tx, &before, now)
}

/// Records that a Thread, which is being deleted, uses none any more.
pub fn drop_uses(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let before: Vec<String> = tx
        .prepare_cached("DELETE FROM attachment_uses WHERE thread_id = ?1 RETURNING attachment_id")?
        .query_map([thread_id.as_str()], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    note_unused(tx, &before, now)
}

/// Whether [`take_due`] has something to delete.
pub fn any_due(connection: &Connection, unused_since: Timestamp) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM attachments WHERE unused_since <= ?1)")?
        .query_row([unused_since.unix_millis()], |row| row.get(0))
}

/// Deletes the Attachments that nothing has used since `unused_since` or longer, and returns how
/// many there were. A file that is no other's is then in none of the [`files`].
pub fn take_due(tx: &mut WriteTx<'_>, unused_since: Timestamp) -> rusqlite::Result<usize> {
    tx.prepare_cached("DELETE FROM attachments WHERE unused_since <= ?1")?
        .execute([unused_since.unix_millis()])
}

/// An id that no Attachment has is left out: a log can come from another database.
fn add_use(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    used_by: UsedBy,
    content_ref: &ContentRef,
) -> rusqlite::Result<()> {
    let id = content_ref.as_str();
    tx.prepare_cached(
        "INSERT OR IGNORE INTO attachment_uses (attachment_id, thread_id, used_by)
         SELECT id, ?2, ?3 FROM attachments WHERE id = ?1",
    )?
    .execute([id, thread_id.as_str(), used_by.as_str()])?;
    tx.prepare_cached("UPDATE attachments SET unused_since = NULL WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

fn note_unused(tx: &mut WriteTx<'_>, ids: &[String], now: Timestamp) -> rusqlite::Result<()> {
    let mut note = tx.prepare_cached(
        "UPDATE attachments SET unused_since = ?2
         WHERE id = ?1 AND unused_since IS NULL
             AND NOT EXISTS (SELECT 1 FROM attachment_uses WHERE attachment_id = ?1)",
    )?;
    for id in ids {
        note.execute(params![id, now.unix_millis()])?;
    }
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredAttachment> {
    let (width, height): (Option<u32>, Option<u32>) = (row.get(4)?, row.get(5)?);
    Ok(StoredAttachment {
        content_ref: ContentRef::new(row.get::<_, String>(0)?),
        name: row.get(1)?,
        media_type: row.get(2)?,
        size: row.get(3).map(from_sql)?,
        dimensions: width
            .zip(height)
            .map(|(width, height)| ImageDimensions { width, height }),
    })
}
