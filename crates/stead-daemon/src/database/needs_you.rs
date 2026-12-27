//! The Needs you items' table. [`needs_you`](crate::needs_you) is the way to change it, which
//! keeps the Environment index in step.

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{WriteTx, get_timestamp, json};
use crate::needs_you::{Content, Item, Kind, Owner, State};

/// Adds `item`, or replaces the one with its id.
pub fn put(tx: &mut WriteTx<'_>, item: &Item) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO needs_you
         (id, kind, owner, title, summary, details, created_at, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        item.id,
        item.kind.as_str(),
        json::encode(&item.owner)?,
        item.content.title,
        item.content.summary,
        json::encode(&item.content.details)?,
        item.created_at.unix_millis(),
        item.state.as_str(),
    ])?;
    Ok(())
}

/// The item with this id, if there is one.
pub fn get(connection: &Connection, id: &str) -> rusqlite::Result<Option<Item>> {
    connection
        .prepare_cached(
            "SELECT id, kind, owner, title, summary, details, created_at, state
             FROM needs_you WHERE id = ?1",
        )?
        .query_row([id], decode)
        .optional()
}

/// The ids of the items that belong to `owner`.
pub fn ids_of(connection: &Connection, owner: &Owner) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached("SELECT id FROM needs_you WHERE owner = ?1")?
        .query_map([json::encode(owner)?], |row| row.get(0))?
        .collect()
}

/// Removes the item with this id. Returns whether there was one.
pub fn delete(tx: &mut WriteTx<'_>, id: &str) -> rusqlite::Result<bool> {
    let deleted = tx
        .prepare_cached("DELETE FROM needs_you WHERE id = ?1")?
        .execute([id])?;
    Ok(deleted > 0)
}

fn decode(row: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get(0)?,
        kind: Kind::from(row.get::<_, String>(1)?),
        owner: json::get(row, 2)?,
        content: Content {
            title: row.get(3)?,
            summary: row.get(4)?,
            details: json::get(row, 5)?,
        },
        created_at: get_timestamp(row, 6)?,
        state: State::from(row.get::<_, String>(7)?),
    })
}
