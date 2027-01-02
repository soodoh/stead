//! The database's schema, as a list of forward-only migrations, and the backups made before
//! running them.
//!
//! To go back to a backup, stop Steady, delete `steady.db-wal` and `steady.db-shm` if they
//! exist, copy the backup over `steady.db`, and start the Steady that it's from.

use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::backup::NO_PROGRESS;
use rusqlite::{Connection, TransactionBehavior};

use super::{OpenError, beside, create_private_file};

/// How many backups are kept.
const KEPT_BACKUPS: usize = 3;

/// Every migration, oldest first. A database's schema version, its `user_version`, is how
/// many of them it has had. So a migration that has shipped never changes, and a new one
/// goes at the end.
pub const MIGRATIONS: &[&str] = &[
    "
    -- Facts about the database itself, by name.
    CREATE TABLE meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    ) STRICT;

    CREATE TABLE threads (
        id TEXT PRIMARY KEY
    ) STRICT;

    -- Each Thread's log. An entry is its JSON on the wire.
    CREATE TABLE thread_log (
        thread_id TEXT NOT NULL REFERENCES threads (id),
        seq INTEGER NOT NULL,
        entry TEXT NOT NULL,
        PRIMARY KEY (thread_id, seq)
    ) STRICT;

    -- The response to each mutating request, by who sent it and their id for it.
    CREATE TABLE dedupe (
        -- `local`, or a Device's id.
        principal TEXT NOT NULL,
        client_request_id TEXT NOT NULL,
        -- Unix time in milliseconds.
        recorded_at INTEGER NOT NULL,
        -- The outcome's JSON on the wire.
        outcome TEXT NOT NULL,
        PRIMARY KEY (principal, client_request_id)
    ) STRICT;
    CREATE INDEX dedupe_by_age ON dedupe (recorded_at);
",
    "
    -- Nothing could create a Thread before this, so the table is empty. If it weren't, a
    -- Thread's log entries would stop the DROP.
    DROP TABLE threads;
    CREATE TABLE threads (
        -- Counts up in the order the Threads were created in, which their ids don't within a
        -- millisecond or after the clock steps back.
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        cwd TEXT NOT NULL,
        title TEXT,
        -- The state's JSON on the wire.
        state TEXT NOT NULL,
        -- The slug of its Harness profile.
        profile TEXT NOT NULL
    ) STRICT;

    -- The commands for each Thread's Harness, numbered in the order they were accepted in.
    CREATE TABLE outbox (
        position INTEGER PRIMARY KEY,
        command_id TEXT NOT NULL UNIQUE,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- The command's body, as JSON.
        body TEXT NOT NULL,
        -- For a message, the user_message item it became.
        item_id TEXT
    ) STRICT;
    CREATE INDEX outbox_by_thread ON outbox (thread_id, position);
",
    "
    -- The holder processes Steady started, the ended ones too.
    CREATE TABLE holders (
        id TEXT PRIMARY KEY,
        -- What it holds, as JSON.
        kind TEXT NOT NULL,
        -- What it runs for: `thread`, and that Thread's id.
        owner_kind TEXT NOT NULL,
        owner_id TEXT NOT NULL,
        socket TEXT NOT NULL,
        spool TEXT NOT NULL,
        -- Unknown until it has started, and until it has answered.
        pid INTEGER,
        protocol_version INTEGER,
        -- What has become of it, as JSON.
        state TEXT NOT NULL,
        -- The seq of the last spool record whose effects are in this database.
        cursor INTEGER NOT NULL
    ) STRICT;

    -- Each Thread's Harness sessions. The one with the highest index is current.
    CREATE TABLE harness_sessions (
        thread_id TEXT NOT NULL REFERENCES threads (id),
        session_index INTEGER NOT NULL,
        -- The Harness's own id for it. Every launch chooses another until it is resumable.
        native_id TEXT,
        -- Whether the Harness has started a Turn in it, so there is something to resume.
        resumable INTEGER NOT NULL DEFAULT 0,
        -- What it last reported about itself. The capabilities are JSON.
        harness_version TEXT,
        capabilities TEXT,
        -- The mapper's state, as JSON.
        mapping_state TEXT NOT NULL,
        -- The holder of its process, if one runs, and the adapter's state blob for it.
        holder_id TEXT REFERENCES holders (id),
        adapter_state TEXT,
        PRIMARY KEY (thread_id, session_index)
    ) STRICT;

    -- Nothing ran a Harness before this, so every message in the outbox is still to be sent.
    INSERT INTO harness_sessions (thread_id, session_index, mapping_state)
    SELECT id, 0, json_object(
        'accepted', json((
            SELECT json_group_object(command_id, item_id) FROM outbox
            WHERE thread_id = threads.id AND item_id IS NOT NULL
        )),
        'interrupt_requested', json(iif(EXISTS (
            SELECT 1 FROM outbox WHERE thread_id = threads.id AND item_id IS NULL
        ), 'true', 'false'))
    ) FROM threads;

    -- What each Thread's Harness is still to be sent: the commands Steady accepted for it,
    -- and what its adapter writes of its own accord. A row goes once the holder has recorded
    -- writing it.
    CREATE TABLE new_outbox (
        -- Counts up in the order the commands were accepted in.
        position INTEGER PRIMARY KEY,
        command_id TEXT NOT NULL UNIQUE,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- The command's body, as JSON, or NULL for the adapter's own.
        body TEXT,
        -- What the holder writes to the Harness, once the adapter has turned the command into
        -- it, and its place among all that is sent to the running process.
        bytes BLOB,
        send_order INTEGER,
        -- Whether a process has already ended without taking the command.
        retried INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    INSERT INTO new_outbox (position, command_id, thread_id, body)
    SELECT position, command_id, thread_id, body FROM outbox;
    DROP TABLE outbox;
    ALTER TABLE new_outbox RENAME TO outbox;
    CREATE INDEX outbox_by_thread ON outbox (thread_id, position);
",
    "
    -- No Thread log said which Turn took each message before this. So every message the
    -- Harness isn't still to take gets the `set_turn` entry it lacks, unless no Turn started
    -- after it. The entry has the message's timestamp, and goes at the end of the log: a
    -- client that resumes from an earlier entry must be sent it.
    WITH
    messages AS MATERIALIZED (
        SELECT thread_id, seq,
            entry ->> '$.body.item.id' AS item_id,
            entry ->> '$.timestamp' AS timestamp
        FROM thread_log
        WHERE entry ->> '$.body.item.type' = 'user_message'
            AND entry ->> '$.body.item.scope' IS NULL
            AND entry ->> '$.turn_id' IS NULL
    ),
    echoes AS MATERIALIZED (
        SELECT thread_id, seq,
            entry ->> '$.body.item_id' AS item_id,
            entry ->> '$.turn_id' AS turn_id
        FROM thread_log
        WHERE entry ->> '$.body.patch.type' = 'set_anchor'
    ),
    turns AS MATERIALIZED (
        SELECT thread_id, seq, entry ->> '$.turn_id' AS turn_id
        FROM thread_log
        WHERE entry ->> '$.body.item.type' = 'turn_started'
    ),
    accepted AS MATERIALIZED (
        SELECT thread_id, value AS item_id
        FROM harness_sessions, json_each(mapping_state, '$.accepted')
    ),
    -- The Turn the message was echoed in. One echoed between Turns, or never, got the next.
    taken AS (
        SELECT thread_id, seq, item_id, timestamp, coalesce(
            (SELECT turn_id FROM echoes
             WHERE echoes.thread_id = messages.thread_id AND echoes.item_id = messages.item_id
             ORDER BY echoes.seq LIMIT 1),
            (SELECT turn_id FROM turns
             WHERE turns.thread_id = messages.thread_id AND turns.seq > messages.seq
             ORDER BY turns.seq LIMIT 1)
        ) AS turn_id
        FROM messages
        WHERE (thread_id, item_id) NOT IN (SELECT thread_id, item_id FROM accepted)
    ),
    added AS (
        SELECT thread_id, item_id, timestamp, turn_id,
            (SELECT max(seq) FROM thread_log WHERE thread_log.thread_id = taken.thread_id)
                + row_number() OVER (PARTITION BY thread_id ORDER BY seq) AS seq
        FROM taken
        WHERE turn_id IS NOT NULL
    )
    INSERT INTO thread_log (thread_id, seq, entry)
    SELECT thread_id, seq, json_object(
        'seq', seq,
        'timestamp', timestamp,
        'turn_id', turn_id,
        'body', json_object(
            'type', 'patch',
            'item_id', item_id,
            'patch', json_object('type', 'set_turn', 'turn_id', turn_id)
        )
    ) FROM added;
",
    "
    -- The Environment index's records as they are now. A value is its JSON.
    CREATE TABLE index_records (
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (kind, key)
    ) STRICT;

    -- The changes that made them so, for a client to resume through. The old ones go, but the
    -- last one always stays: the next takes the seq after it.
    CREATE TABLE index_changes (
        seq INTEGER PRIMARY KEY,
        -- Unix time in milliseconds.
        recorded_at INTEGER NOT NULL,
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        -- The record's new value, as JSON, or NULL when the record was removed.
        value TEXT
    ) STRICT;
",
    "
    -- Each Thread's read watermark, which every Device shares: the seq of the last entry of its
    -- log that the user has read, or 0.
    ALTER TABLE threads ADD COLUMN read_seq INTEGER NOT NULL DEFAULT 0;
",
    "
    -- What each Thread runs on, beside its profile. The model and the effort are the Harness's
    -- names, and the access level is its JSON on the wire. Every Thread had full access before.
    ALTER TABLE threads ADD COLUMN model TEXT;
    ALTER TABLE threads ADD COLUMN effort TEXT;
    ALTER TABLE threads ADD COLUMN access_level TEXT NOT NULL DEFAULT '\"full_access\"';
    ALTER TABLE threads ADD COLUMN plan_mode INTEGER NOT NULL DEFAULT 0;
    -- What it was started from, as its JSON on the wire, if anything.
    ALTER TABLE threads ADD COLUMN parent TEXT;
    -- How the Thread's next Harness session starts, as JSON, while the process of the current one
    -- still has to end first.
    ALTER TABLE threads ADD COLUMN next_session TEXT;

    -- How a Harness session started, as JSON, or NULL for a Thread's first.
    ALTER TABLE harness_sessions ADD COLUMN start TEXT;
    -- The Harness and the home directory it was last launched with, as JSON. It is NULL until
    -- then, and for sessions from before this, which are all Claude's in its own home.
    ALTER TABLE harness_sessions ADD COLUMN continuation_key TEXT;
    -- What its process runs with, as JSON, for as long as one runs. One from before this has
    -- none, and is replaced.
    ALTER TABLE harness_sessions ADD COLUMN runs_with TEXT;

    -- Whether the adapter has been given the command. Until it turns the command into bytes, it
    -- keeps it for later.
    ALTER TABLE outbox ADD COLUMN given INTEGER NOT NULL DEFAULT 0;
",
    "
    -- Projects: git repositories on this Environment that Threads and Terminals belong to.
    CREATE TABLE projects (
        -- Counts up in the order the Projects were added in.
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        -- The canonical path of the repository's main working tree.
        path TEXT NOT NULL UNIQUE,
        title TEXT,
        found_by_root INTEGER NOT NULL DEFAULT 0,
        missing INTEGER NOT NULL DEFAULT 0,
        remote_url TEXT
    ) STRICT;

    -- The Project a Thread belongs to, if its directory is in one.
    ALTER TABLE threads ADD COLUMN project_id TEXT REFERENCES projects (id) ON DELETE SET NULL;
    CREATE INDEX threads_by_project ON threads (project_id);
",
    "
    -- The last Harness-native anchor seen on an unscoped event of this session, as JSON
    -- (`{kind, value}`), for external-writer detection and catch-up.
    ALTER TABLE harness_sessions ADD COLUMN last_anchor TEXT;
    -- Whether the running process of this session is stale (for example after another program
    -- wrote to the session) and must be replaced before taking more work.
    ALTER TABLE harness_sessions ADD COLUMN process_stale INTEGER NOT NULL DEFAULT 0;
    -- A pending Claude Rewind cut (`{kind, value}` JSON) that has not yet persisted a Turn to
    -- disk, so a relaunched process passes `--resume-session-at` unless external Turns supersede
    -- it first.
    ALTER TABLE harness_sessions ADD COLUMN pending_rewind TEXT;

    -- Backfill `last_anchor` for existing sessions from the last unscoped item anchor in their
    -- Thread log, where Stead knows the Harness's anchor scheme.
    UPDATE harness_sessions
    SET last_anchor = (
        SELECT json_object(
            'kind',
            CASE coalesce(harness_sessions.continuation_key ->> '$.harness', 'claude')
                WHEN 'claude' THEN 'claude_uuid'
                WHEN 'pi' THEN 'pi_entry_id'
            END,
            'value',
            anchor_value
        )
        FROM (
            SELECT
                tl.seq,
                coalesce(
                    CASE WHEN tl.entry ->> '$.body.type' = 'create'
                         AND tl.entry ->> '$.body.item.scope' IS NULL
                         AND tl.entry ->> '$.body.item.session_index' = harness_sessions.session_index
                         AND tl.entry ->> '$.body.item.anchor' IS NOT NULL
                         AND NOT EXISTS (
                             SELECT 1 FROM thread_log AS moved
                             WHERE moved.thread_id = tl.thread_id
                               AND moved.seq > tl.seq
                               AND moved.entry ->> '$.body.type' = 'create'
                               AND moved.entry ->> '$.body.item.id' = tl.entry ->> '$.body.item.id'
                         )
                         THEN tl.entry ->> '$.body.item.anchor' END,
                    CASE WHEN tl.entry ->> '$.body.type' = 'patch'
                         AND tl.entry ->> '$.body.patch.type' = 'set_anchor'
                         AND EXISTS (
                             SELECT 1 FROM thread_log AS created
                             WHERE created.thread_id = tl.thread_id
                               AND created.entry ->> '$.body.type' = 'create'
                               AND created.entry ->> '$.body.item.id' = tl.entry ->> '$.body.item_id'
                               AND created.entry ->> '$.body.item.scope' IS NULL
                               AND created.entry ->> '$.body.item.session_index' = harness_sessions.session_index
                               AND NOT EXISTS (
                                   SELECT 1 FROM thread_log AS moved
                                   WHERE moved.thread_id = created.thread_id
                                     AND moved.seq > created.seq
                                     AND moved.entry ->> '$.body.type' = 'create'
                                     AND moved.entry ->> '$.body.item.id' = created.entry ->> '$.body.item.id'
                               )
                         )
                         THEN tl.entry ->> '$.body.patch.anchor' END
                ) AS anchor_value
            FROM thread_log AS tl
            WHERE tl.thread_id = harness_sessions.thread_id
        )
        WHERE anchor_value IS NOT NULL
        ORDER BY seq DESC
        LIMIT 1
    )
    WHERE coalesce(continuation_key ->> '$.harness', 'claude') IN ('claude', 'pi');
",
    "
    -- Whether the user chose the Thread's title (so Harness `title_changed` events leave it alone).
    ALTER TABLE threads ADD COLUMN title_user_set INTEGER NOT NULL DEFAULT 0;
    UPDATE threads SET title_user_set = 1 WHERE title IS NOT NULL;
    -- When the owner last acted in the Thread, or a Turn that they started ended (Unix time in
    -- milliseconds). A Turn that the Harness starts by itself doesn't count.
    ALTER TABLE threads ADD COLUMN owner_activity_at INTEGER;
    -- When a usage limit resets, while the Thread is `waiting_for_reset` (Unix time in ms).
    ALTER TABLE threads ADD COLUMN resets_at INTEGER;

    -- Slash commands and skills advertised by the running Harness, as JSON.
    ALTER TABLE harness_sessions ADD COLUMN commands TEXT;
    -- Live Background work reported by the running Harness, as JSON (`BackgroundWorkReport`).
    ALTER TABLE harness_sessions ADD COLUMN background_work TEXT;

    -- The approval requests and questions of each Thread, by the Harness's own id for them.
    -- `payload` is what an answer is checked against, and `resolved_by` who gave it, as JSON.
    CREATE TABLE open_requests (
        thread_id TEXT NOT NULL REFERENCES threads (id),
        request_id TEXT NOT NULL,
        item_id TEXT NOT NULL,
        payload TEXT NOT NULL,
        status TEXT NOT NULL,
        resolved_by TEXT,
        PRIMARY KEY (thread_id, request_id)
    ) STRICT;
",
    "
    -- Non-ephemeral Terminals. Ephemeral Terminals (popups and sign-in Terminals) live only in
    -- memory and are never persisted here or added to Open items. Only their holders are in
    -- `holders`.
    CREATE TABLE terminals (
        -- Counts up in the order the Terminals were created in.
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        -- Every non-ephemeral Terminal belongs to a Project, and optionally to one Thread.
        project_id TEXT NOT NULL REFERENCES projects (id),
        thread_id TEXT REFERENCES threads (id),
        -- `shell` or `command`, as JSON.
        kind TEXT NOT NULL,
        -- `keep` or `close`, as JSON.
        on_exit TEXT NOT NULL,
        -- Working directory used when launching and restarting the Terminal.
        launch_cwd TEXT NOT NULL,
        -- How to launch or restart the Terminal's program, as JSON (`TerminalCommand`).
        command TEXT NOT NULL,
        -- Last title reported via OSC 0/2, if any.
        title TEXT,
        -- Current working directory (OSC 7, else foreground process cwd, else `launch_cwd`).
        cwd TEXT NOT NULL,
        -- Last reported foreground program (`ForegroundProgram`), as JSON, if known.
        foreground_program TEXT,
        -- Current size in character cells.
        columns INTEGER NOT NULL,
        rows INTEGER NOT NULL,
        -- `running` or `ended` with reason (`TerminalState`), as JSON.
        state TEXT NOT NULL,
        -- Whether clients can attach (0 when an incompatible M2 holder was left running).
        attachable INTEGER NOT NULL DEFAULT 1,
        bell_count INTEGER NOT NULL DEFAULT 0,
        output_count INTEGER NOT NULL DEFAULT 0,
        -- The current PTY holder in `holders`, if one was started.
        holder_id TEXT REFERENCES holders (id)
    ) STRICT;
    CREATE INDEX terminals_by_project ON terminals (project_id);
    CREATE INDEX terminals_by_thread ON terminals (thread_id);
",
    "
    -- One Open items record per Project: open Threads with their Tab/Pane layout JSON and
    -- monotonic revision, plus open non-ephemeral Terminals.
    CREATE TABLE open_items (
        project_id TEXT PRIMARY KEY REFERENCES projects (id)
    ) STRICT;

    CREATE TABLE open_item_threads (
        position INTEGER PRIMARY KEY,
        project_id TEXT NOT NULL REFERENCES open_items (project_id),
        thread_id TEXT NOT NULL UNIQUE REFERENCES threads (id),
        -- `stead_protocol::layout::ThreadLayout` as JSON.
        layout TEXT NOT NULL,
        -- Monotonic layout revision (< 2^53), matching `layout`'s `revision` field.
        revision INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE INDEX open_item_threads_by_project ON open_item_threads (project_id, position);

    CREATE TABLE open_item_terminals (
        position INTEGER PRIMARY KEY,
        project_id TEXT NOT NULL REFERENCES open_items (project_id),
        terminal_id TEXT NOT NULL UNIQUE REFERENCES terminals (id)
    ) STRICT;
    CREATE INDEX open_item_terminals_by_project ON open_item_terminals (project_id, position);

    -- Backfill existing Projects, Project-linked Threads, and non-ephemeral Terminals.
    INSERT INTO open_items (project_id)
    SELECT id FROM projects ORDER BY position;

    INSERT INTO open_item_threads (project_id, thread_id, layout, revision)
    SELECT project_id, id, '{\"version\":1,\"revision\":0,\"conversation_pane\":null,\"tabs\":[]}', 0
    FROM threads
    WHERE project_id IS NOT NULL
    ORDER BY position;

    INSERT INTO open_item_terminals (project_id, terminal_id)
    SELECT project_id, id
    FROM terminals
    ORDER BY position;
",
    "
    -- Optional mode-0600 input file path in Steady's runtime directory for `{file}` substitution,
    -- deleted when the Terminal ends (including across Steady restarts).
    ALTER TABLE terminals ADD COLUMN input_file TEXT;
",
    "
    -- The Worktrees that Steady made.
    CREATE TABLE worktrees (
        id INTEGER PRIMARY KEY,
        -- The path of the Project's repository. A Worktree outlives its Project here.
        repo TEXT NOT NULL,
        path TEXT NOT NULL UNIQUE,
        -- The branch that Steady last knew it to be on.
        branch TEXT NOT NULL,
        -- The commit that it was on without a branch, until it is made again.
        detached_at TEXT,
        -- 0 until the branch is named after its Thread's title, unless it got a name at first.
        is_named INTEGER NOT NULL,
        -- How far it is with its setup command (`Stage`), as JSON.
        stage TEXT NOT NULL,
        -- The Thread that gets the Tab of the setup Terminal.
        setup_thread_id TEXT REFERENCES threads (id) ON DELETE SET NULL,
        -- The last setup Terminal, which can be gone.
        setup_terminal_id TEXT
    ) STRICT;

    -- The Worktree that the Thread works in, unless it works somewhere else.
    ALTER TABLE threads ADD COLUMN worktree_id INTEGER REFERENCES worktrees (id);
    CREATE INDEX threads_by_worktree ON threads (worktree_id);
",
    "
    -- What waits on the user. Each row is mirrored as a `needs_you` record in the Environment
    -- index, and goes once it is resolved.
    CREATE TABLE needs_you (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        -- The object it belongs to (`Owner`), as JSON.
        owner TEXT NOT NULL,
        title TEXT NOT NULL,
        summary TEXT,
        -- The fields of the record that only its kind has, as a JSON object.
        details TEXT NOT NULL,
        -- Unix time in milliseconds.
        created_at INTEGER NOT NULL,
        state TEXT NOT NULL
    ) STRICT;
    CREATE INDEX needs_you_by_owner ON needs_you (owner);
",
    "
    -- The pull requests and issues that each Thread is linked to. `database::links` says when a
    -- link comes and goes.
    CREATE TABLE thread_links (
        -- Counts up in the order the links were made in, and never comes again: a higher one is how
        -- the forge monitor knows a new link.
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- `owner/name` on GitHub, in lowercase.
        repository TEXT NOT NULL,
        -- `pull_request` or `issue`, as JSON.
        kind TEXT NOT NULL,
        number INTEGER NOT NULL,
        -- Whether somebody linked it, rather than Steady finding it from the Thread's branch.
        is_linked INTEGER NOT NULL DEFAULT 0,
        -- Whether it is a pull request from the branch that the Thread is on.
        is_on_branch INTEGER NOT NULL DEFAULT 0,
        -- Since when the Thread owns the pull request (Unix time in milliseconds), or NULL for one
        -- that is only context, and for an issue.
        owned_since INTEGER,
        -- What the forge last said about it (`Item`), as JSON, once it has.
        item TEXT,
        UNIQUE (thread_id, repository, kind, number)
    ) STRICT;

    -- When the Thread was archived (Unix time in milliseconds), or NULL while it is active.
    ALTER TABLE threads ADD COLUMN archived_at INTEGER;
    -- When a pull request that the Thread owns last merged or closed (Unix time in milliseconds),
    -- while the Thread is still to be archived for that. It isn't as long as it owns an open one.
    ALTER TABLE threads ADD COLUMN pull_requests_closed_at INTEGER;
    -- The last branch that Steady saw the Thread on, and since when it has been on it (Unix time in
    -- milliseconds).
    ALTER TABLE threads ADD COLUMN branch TEXT;
    ALTER TABLE threads ADD COLUMN branch_since INTEGER;
",
    "
    -- The messages that wait until a Thread's Turn ends, from `position` 0. `item_id` is the id that
    -- each one's `user_message` item in the Thread log gets once it is sent.
    CREATE TABLE thread_queue (
        thread_id TEXT NOT NULL REFERENCES threads (id),
        position INTEGER NOT NULL,
        item_id TEXT NOT NULL UNIQUE,
        text TEXT NOT NULL,
        PRIMARY KEY (thread_id, position)
    ) STRICT;
    -- Whether they wait until the user sends something, even with no Turn running.
    ALTER TABLE threads ADD COLUMN queue_held INTEGER NOT NULL DEFAULT 0;
",
    "
    -- The messages from Stead to each Thread's agent, in the order of their ids.
    CREATE TABLE stead_messages (
        -- Never comes again, so that taking back one that is gone can't hit another.
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- Why Stead sends it (a list of `SteadReason`), as JSON.
        reasons TEXT NOT NULL,
        text TEXT NOT NULL,
        -- The `user_message` item in the Thread log that it went out in, or NULL while it waits.
        item_id TEXT
    ) STRICT;
    CREATE INDEX stead_messages_by_thread ON stead_messages (thread_id, id);
",
    "
    -- The values of the model options that a Thread chose, by the options' ids, as a JSON object.
    ALTER TABLE threads ADD COLUMN model_options TEXT NOT NULL DEFAULT '{}';
    -- The model options that the Harness last said it offers (a `Report`), as JSON, or NULL when it
    -- has said nothing. It outlasts the process, and says which profile and model it is for.
    ALTER TABLE harness_sessions ADD COLUMN model_options TEXT;
",
    "
    -- How often in a row Steady has had each Thread's agent go on after an interruption, since its
    -- last completed Turn.
    ALTER TABLE threads ADD COLUMN recoveries INTEGER NOT NULL DEFAULT 0;
",
    "
    -- For a native Claude Fork, the seq of the last copied item whose `claude_uuid` anchor may
    -- still need translation once Claude writes the forked transcript on its first Turn.
    ALTER TABLE harness_sessions ADD COLUMN fork_anchor_limit INTEGER;
",
    "
    -- Per-Turn token and cost usage for the Cost & tokens page (#86). Never in the Thread log.
    -- `thread_id` has no foreign key so deleting a Thread preserves historical spend.
    CREATE TABLE turn_usage (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        thread_id TEXT NOT NULL,
        turn_id TEXT NOT NULL,
        -- When the Turn ended (Unix time in milliseconds).
        ended_at INTEGER NOT NULL,
        harness TEXT NOT NULL,
        profile TEXT NOT NULL,
        billing_account TEXT NOT NULL,
        model TEXT NOT NULL,
        -- Empty when unknown.
        speed TEXT NOT NULL DEFAULT '',
        input_tokens INTEGER NOT NULL,
        cache_read_tokens INTEGER NOT NULL,
        cache_write_tokens INTEGER NOT NULL,
        output_tokens INTEGER NOT NULL,
        -- Billionths of `cost_currency`, or NULL when the Harness reported no cost.
        cost_nanos INTEGER,
        cost_currency TEXT
    ) STRICT;
    CREATE INDEX turn_usage_by_ended_at ON turn_usage (ended_at);
    CREATE INDEX turn_usage_by_thread ON turn_usage (thread_id);
    CREATE UNIQUE INDEX turn_usage_by_thread_turn
        ON turn_usage (thread_id, turn_id)
        WHERE turn_id <> '';

    -- Durable usage-limit resume schedule and retry state per Thread.
    CREATE TABLE usage_limit_resumes (
        thread_id TEXT PRIMARY KEY REFERENCES threads (id),
        -- `scheduled` or `refused`.
        status TEXT NOT NULL,
        -- When Steady will next try to resume (Unix time in milliseconds), NULL when `refused`.
        resume_at INTEGER,
        -- Which fixed-interval retry is scheduled (0 for initial reset time or a fresh future
        -- reset time; 1..=3 for the 2, 5, and 15 minute retries).
        retry INTEGER NOT NULL DEFAULT 0
    ) STRICT;

    -- Latest quota readings per (billing account, source), aggregated into `quota` Environment
    -- index records (one per billing account).
    CREATE TABLE quota_readings (
        account TEXT NOT NULL,
        -- Canonical JSON of `stead_protocol::quota::QuotaSource`.
        source TEXT NOT NULL,
        -- JSON array of `stead_protocol::quota::QuotaWindow`.
        windows TEXT NOT NULL,
        -- When this reading was collected (Unix time in milliseconds).
        updated_at INTEGER NOT NULL,
        -- Seconds after `updated_at` before this reading becomes stale.
        stale_after_secs INTEGER NOT NULL,
        PRIMARY KEY (account, source)
    ) STRICT;
",
    "
    -- Hidden git-ref checkpoints captured at Turn boundaries (ADR 0008).
    -- `thread_id` has no foreign key so rows for a deleted Thread survive until its hidden refs
    -- are deleted (or kept while a live Fork's copied `turn_diff` items still reference them).
    CREATE TABLE checkpoints (
        thread_id TEXT NOT NULL,
        turn_id TEXT NOT NULL,
        -- Canonical repository path holding the refs; outlives the Project row for `project_delete`.
        repo TEXT NOT NULL,
        start_ref TEXT NOT NULL,
        start_commit TEXT NOT NULL,
        end_ref TEXT,
        end_commit TEXT,
        start_head TEXT,
        start_reflog_count INTEGER NOT NULL DEFAULT 0,
        end_head TEXT,
        pulled INTEGER NOT NULL DEFAULT 0,
        merged INTEGER NOT NULL DEFAULT 0,
        refs_synced INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (thread_id, turn_id)
    ) STRICT;
    CREATE INDEX checkpoints_by_repo ON checkpoints (repo);
    CREATE INDEX checkpoints_by_refs ON checkpoints (start_ref, end_ref);

    -- Pre-prompt workspace snapshot waiting to be promoted once `TurnStarted` assigns a Turn id.
    -- Carries no foreign key on `threads(id)` so deleting a Thread before `TurnStarted` still
    -- leaves its repository path available for post-commit cleanup of `pending-start`.
    CREATE TABLE pending_checkpoints (
        thread_id TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        commit_oid TEXT NOT NULL,
        head_oid TEXT,
        reflog_count INTEGER NOT NULL DEFAULT 0
    ) STRICT;
",
    "
    -- Thread lifecycle fields (#199): Pin, synced Draft text, when a Pin or owner message last
    -- cancelled any pending PR-close auto-archive (closing the race before the forge monitor sees
    -- the merge), and a durable flag for #84's end-of-step archive hook.
    ALTER TABLE threads ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE threads ADD COLUMN draft TEXT;
    ALTER TABLE threads ADD COLUMN pr_close_cancelled_at INTEGER;
    ALTER TABLE threads ADD COLUMN pending_step_archive INTEGER NOT NULL DEFAULT 0;
",
    "
    -- Latest Suggested reply offered by the Harness for this session, if any (#480). Never in
    -- the Thread log. Cleared when a message is sent, a Turn starts, or the Harness session
    -- changes.
    ALTER TABLE harness_sessions ADD COLUMN suggested_reply TEXT;
",
    "
    -- Workflow persistence (#286): version source closures, active Workflow definitions, Runs,
    -- durable calls, journaled clock/random reads, metadata updates, deleted-Run key receipts,
    -- Pool and concurrency FIFO queues, Store entries with ABA-safe revision tombstones, and
    -- workflow timers.

    -- Source closure of one version of a Workflow entry point, kept so pinned Runs survive reloads.
    CREATE TABLE workflow_versions (
        version TEXT PRIMARY KEY,
        entry_path TEXT NOT NULL,
        -- JSON object mapping canonical relative path to TypeScript source.
        sources TEXT NOT NULL
    ) STRICT;

    -- Active top-level entry points from the last good folder load, including files that export
    -- `export default []` (0 definitions), so startup/execve recovery restores `LoadedEntry`s
    -- losslessly.
    CREATE TABLE workflow_entries (
        entry_path TEXT PRIMARY KEY,
        version TEXT NOT NULL REFERENCES workflow_versions (version)
    ) STRICT;

    -- Active Workflow definitions from the last good folder load, for startup/execve recovery.
    CREATE TABLE workflow_definitions (
        name TEXT PRIMARY KEY,
        entry_path TEXT NOT NULL REFERENCES workflow_entries (entry_path),
        version TEXT NOT NULL REFERENCES workflow_versions (version),
        -- Declaration order within the entry point.
        position INTEGER NOT NULL,
        -- `stead_engine::WorkflowDefinition` as JSON.
        definition TEXT NOT NULL
    ) STRICT;
    CREATE INDEX workflow_definitions_by_entry ON workflow_definitions (entry_path, position);

    -- Workflow Runs. This table and the per-Run journal tables below intentionally omit
    -- `REFERENCES` foreign keys: `stead-engine` writes `concurrency` places before `put_run` when
    -- starting a capped Run, `JournalStore` permits independent writes, and `remove_run` cleans up
    -- all per-Run rows explicitly while leaving receipts, version sources, Store entries, and
    -- Trigger timers intact.
    CREATE TABLE workflow_runs (
        id TEXT PRIMARY KEY,
        workflow TEXT NOT NULL,
        key TEXT,
        version TEXT NOT NULL,
        upgrade_to TEXT,
        -- JSON payload value.
        payload TEXT NOT NULL,
        title TEXT,
        -- JSON array of tag strings.
        tags TEXT NOT NULL,
        -- `stead_engine::RunSubject` as JSON, or NULL.
        subject TEXT,
        state TEXT NOT NULL,
        -- `stead_engine::RunEnd` as JSON, or NULL.
        end_json TEXT,
        stop_agents INTEGER NOT NULL,
        -- JSON return value (`null` is `\"null\"`), or NULL for JavaScript `undefined`.
        result TEXT,
        -- `stead_engine::JsError` as JSON, or NULL.
        error TEXT,
        resumes INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        started_at INTEGER,
        finished_at INTEGER
    ) STRICT;
    CREATE UNIQUE INDEX workflow_runs_by_key
        ON workflow_runs (workflow, key)
        WHERE key IS NOT NULL;
    CREATE INDEX workflow_runs_by_order
        ON workflow_runs (coalesce(started_at, created_at) DESC, id DESC);
    CREATE INDEX workflow_runs_by_workflow_order
        ON workflow_runs (workflow, coalesce(started_at, created_at) DESC, id DESC);
    CREATE INDEX workflow_runs_by_state ON workflow_runs (state);
    CREATE INDEX workflow_runs_by_subject
        ON workflow_runs (subject)
        WHERE subject IS NOT NULL;

    -- Receipts left behind when a keyed Run is deleted so its `(workflow, key)` cannot be reused.
    CREATE TABLE workflow_deleted_keys (
        workflow TEXT NOT NULL,
        key TEXT NOT NULL,
        run_id TEXT NOT NULL,
        deleted_at INTEGER NOT NULL,
        PRIMARY KEY (workflow, key)
    ) STRICT;

    -- Durable calls of each Run, keyed by `(run_id, name)`.
    CREATE TABLE workflow_calls (
        run_id TEXT NOT NULL,
        name TEXT NOT NULL,
        kind TEXT NOT NULL,
        on_end INTEGER NOT NULL,
        started_at INTEGER NOT NULL,
        due_at INTEGER,
        entered_order INTEGER,
        -- `stead_engine::Retrying` as JSON, or NULL.
        retrying TEXT,
        -- `stead_engine::Settled` as JSON, or NULL.
        settled TEXT,
        -- `stead_engine::ConsoleLog` as JSON.
        console TEXT NOT NULL,
        PRIMARY KEY (run_id, name)
    ) STRICT;

    -- Journaled `Date.now()` and `Math.random()` reads outside Steps.
    -- `has_after` avoids SQLite NULL-distinctness in the primary key and keeps `None` distinct
    -- from `Some(\"\")`.
    CREATE TABLE workflow_clock_reads (
        run_id TEXT NOT NULL,
        source TEXT NOT NULL,
        on_end INTEGER NOT NULL,
        has_after INTEGER NOT NULL,
        after TEXT NOT NULL,
        ordinal INTEGER NOT NULL,
        value REAL NOT NULL,
        PRIMARY KEY (run_id, source, on_end, has_after, after, ordinal)
    ) STRICT;

    -- Journaled metadata updates (`title`, `tags`, `subject`) per Run, ordered by `sequence`.
    CREATE TABLE workflow_metadata_updates (
        run_id TEXT NOT NULL,
        sequence INTEGER NOT NULL,
        at INTEGER NOT NULL,
        on_end INTEGER NOT NULL,
        step TEXT,
        after TEXT,
        ordinal INTEGER NOT NULL,
        -- `stead_engine::MetadataChange` as JSON.
        change TEXT NOT NULL,
        PRIMARY KEY (run_id, sequence)
    ) STRICT;

    -- Named Pool places (held and waiting) in strict FIFO arrival order.
    CREATE TABLE workflow_pool_places (
        position INTEGER PRIMARY KEY AUTOINCREMENT,
        pool TEXT NOT NULL,
        run_id TEXT NOT NULL,
        call TEXT NOT NULL,
        held INTEGER NOT NULL,
        UNIQUE (pool, run_id, call)
    ) STRICT;
    CREATE INDEX workflow_pool_places_by_pool ON workflow_pool_places (pool, position);
    CREATE INDEX workflow_pool_places_by_run ON workflow_pool_places (run_id, position);

    -- Workflow `concurrency` cap places (held and waiting) in strict FIFO arrival order.
    CREATE TABLE workflow_concurrency_places (
        position INTEGER PRIMARY KEY AUTOINCREMENT,
        workflow TEXT NOT NULL,
        run_id TEXT NOT NULL,
        held INTEGER NOT NULL,
        UNIQUE (workflow, run_id)
    ) STRICT;
    CREATE INDEX workflow_concurrency_places_by_workflow
        ON workflow_concurrency_places (workflow, position);
    CREATE INDEX workflow_concurrency_places_by_run
        ON workflow_concurrency_places (run_id);

    -- Shared workflow Store entries. Deleting an entry sets `value = NULL` (a tombstone) while
    -- retaining `high_revision` so deleted-and-recreated keys never repeat an older revision.
    CREATE TABLE workflow_store (
        key TEXT PRIMARY KEY,
        -- JSON value (`null` is `\"null\"`), or NULL when deleted.
        value TEXT,
        revision INTEGER NOT NULL,
        high_revision INTEGER NOT NULL,
        writer TEXT,
        updated_at INTEGER NOT NULL
    ) STRICT;

    -- Durable workflow timers (`call`, `resume`, and `trigger`).
    CREATE TABLE workflow_timers (
        kind TEXT NOT NULL,
        -- Run id for `call` and `resume`; Workflow name for `trigger`.
        owner TEXT NOT NULL,
        -- Call name for `call`, empty string for `resume`, canonical Trigger key for `trigger`.
        subkey TEXT NOT NULL,
        due_at INTEGER NOT NULL,
        PRIMARY KEY (kind, owner, subkey)
    ) STRICT;
    CREATE INDEX workflow_timers_by_due ON workflow_timers (due_at, kind, owner, subkey);
    CREATE INDEX workflow_timers_by_owner
        ON workflow_timers (owner)
        WHERE kind IN ('call', 'resume');
",
    "
    -- Thread log full-text search index (#203).
    -- Companion metadata table gives each indexed item a stable integer rowid shared with the
    -- contentless FTS5 table below, supporting filters and targeted deletion without duplicating
    -- item text inside FTS5.
    CREATE TABLE thread_search_items (
        id INTEGER PRIMARY KEY,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        item_id TEXT NOT NULL,
        session_index INTEGER NOT NULL,
        kind TEXT NOT NULL,
        origin TEXT NOT NULL,
        scope TEXT,
        UNIQUE (thread_id, item_id)
    ) STRICT;
    CREATE INDEX thread_search_items_by_thread ON thread_search_items (thread_id);

    CREATE VIRTUAL TABLE thread_search_fts USING fts5(
        text,
        tokenize='trigram remove_diacritics 1',
        content='',
        contentless_delete=1
    );
",
    "
    -- Automatic Thread titling and single refinement (#202).
    -- `title_source` distinguishes `user`, `generated` (including a parent-given title on a
    -- Delegated thread), `fallback`, and `harness`.
    -- `title_refined` becomes 1 once auto-refinement has changed the title.
    -- `title_checked_count` records the eligible user-message count at the last completed title
    -- check so unchanged counts do not re-invoke text generation.
    -- `title_pending` durably queues `initial`, `refine`, or `regenerate` across restarts.
    -- `title_pending_seq` increments on each queued job so stale completions cannot clear newer jobs.
    ALTER TABLE threads ADD COLUMN title_source TEXT;
    UPDATE threads SET title_source = 'user' WHERE title_user_set = 1;
    UPDATE threads SET title_source = 'harness' WHERE title_user_set = 0 AND title IS NOT NULL;
    ALTER TABLE threads ADD COLUMN title_refined INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE threads ADD COLUMN title_checked_count INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE threads ADD COLUMN title_pending TEXT;
    ALTER TABLE threads ADD COLUMN title_pending_seq INTEGER NOT NULL DEFAULT 0;
",
    "
    -- What is still to be done about the end of each Thread's last Turn (#205). A Thread that has
    -- nothing to say here has no row.
    CREATE TABLE turn_ends (
        thread_id TEXT PRIMARY KEY REFERENCES threads (id),
        -- The completed Turn that the user may still have to be told of.
        turn_id TEXT,
        -- Whether something has held it up, and then when the wait after that is over.
        held INTEGER NOT NULL,
        due_at INTEGER,
        -- When the last agent in the background ended, since the last Turn started.
        agents_ended_at INTEGER,
        -- For a Delegated thread: whether it has finished its task, and whether what it does now
        -- goes back to a message that the owner sent after that.
        task_done INTEGER NOT NULL,
        for_owner INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX turn_ends_pending ON turn_ends (turn_id) WHERE turn_id IS NOT NULL;
",
    "
    -- The files that Steady stores (#481). Those with the same content are one `file`, in a
    -- directory beside the database.
    CREATE TABLE attachments (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        file TEXT NOT NULL,
        media_type TEXT NOT NULL,
        size INTEGER NOT NULL,
        -- For an image, if they are known.
        width INTEGER,
        height INTEGER,
        -- Since when nothing has used it, or NULL while something does.
        unused_since INTEGER,
        UNIQUE (sha256, name)
    ) STRICT;
    CREATE INDEX attachments_unused ON attachments (unused_since) WHERE unused_since IS NOT NULL;

    -- What of a Thread uses each: its `log`, its `draft` or its `queue`.
    CREATE TABLE attachment_uses (
        attachment_id TEXT NOT NULL REFERENCES attachments (id),
        thread_id TEXT NOT NULL REFERENCES threads (id),
        used_by TEXT NOT NULL,
        PRIMARY KEY (attachment_id, thread_id, used_by)
    ) STRICT;
    CREATE INDEX attachment_uses_by_thread ON attachment_uses (thread_id, used_by);

    -- The files of a Draft and of a queued message, as they are on the wire.
    ALTER TABLE threads ADD COLUMN draft_attachments TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE thread_queue ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]';
",
    "
    -- Safe process replacement and passive messages from Stead (#468).
    -- `process_replace_now` bypasses waiting for Background work when the owner asks to apply new
    -- profile settings now.
    ALTER TABLE harness_sessions ADD COLUMN process_replace_now INTEGER NOT NULL DEFAULT 0;
    -- Durable waiting profile switch (`ThreadOptions` as JSON) waiting for Background work to end.
    ALTER TABLE threads ADD COLUMN pending_profile_switch TEXT;
    -- Internal option (for Delegated threads and workflow steps) to resume on any lost Background
    -- work, not only Subagents.
    ALTER TABLE threads ADD COLUMN resume_any_lost_work INTEGER NOT NULL DEFAULT 0;
    -- Whether a waiting message from Stead starts a Turn of its own (1), or rides along with the
    -- next message without starting a Turn (0).
    ALTER TABLE stead_messages ADD COLUMN starts_turn INTEGER NOT NULL DEFAULT 1;
",
    "
    -- Migration of the Harness sessions that Steady didn't start (#201).
    -- Whether Migration made the Thread, so that later runs may add to it.
    ALTER TABLE threads ADD COLUMN is_migrated INTEGER NOT NULL DEFAULT 0;
    -- Whether its directory is a git worktree that T3 Code made for it. It counts as the Thread's
    -- own for pull requests, but Steady never removes it, so it isn't among the `worktrees`.
    ALTER TABLE threads ADD COLUMN has_t3_worktree INTEGER NOT NULL DEFAULT 0;

    -- The Subagents that Migration read from a Harness session of their own.
    CREATE TABLE migrated_subagents (
        harness TEXT NOT NULL,
        native_id TEXT NOT NULL,
        thread_id TEXT NOT NULL REFERENCES threads (id),
        -- The Thread's Harness session that it belongs to.
        session_index INTEGER NOT NULL,
        -- The last of its records that is in the Thread log, as JSON.
        last_anchor TEXT,
        -- The mapper's state, as JSON, for one that only T3 Code knew as a Subagent. The state of
        -- the Thread's Harness session has any other.
        mapping_state TEXT,
        PRIMARY KEY (harness, native_id)
    ) STRICT;
    CREATE INDEX migrated_subagents_by_thread ON migrated_subagents (thread_id);
",
    "
    -- Paired Devices and single-use pairing codes (#211), with Web Push fields for #140.
    CREATE TABLE devices (
        -- Counts up in the order the Devices paired in, which ULIDs don't within a millisecond or
        -- after the clock steps back.
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        -- `stead`, `web`, or `other`, as JSON on the wire.
        client_kind TEXT NOT NULL,
        -- 64 lowercase hex digits (32-byte Ed25519 public key).
        public_key TEXT NOT NULL,
        -- `full` in v1, as JSON on the wire.
        role TEXT NOT NULL,
        -- Unix time in milliseconds.
        paired_at INTEGER NOT NULL,
        last_seen_at INTEGER,
        -- The Route it was last connected through, as Steady saw it (such as the `/ws` `Host`).
        last_route TEXT,
        -- Unix time in milliseconds when revoked, or NULL while paired.
        revoked_at INTEGER,
        -- Web Push subscription (#140): endpoint, keys, origin, per-kind switches (JSON object),
        -- and last delivery error. Cleared when the Device is revoked.
        push_endpoint TEXT,
        push_p256dh TEXT,
        push_auth TEXT,
        push_origin TEXT,
        push_kinds TEXT,
        push_last_error TEXT
    ) STRICT;

    -- Single-use pairing codes (#211), stored only as SHA-256 hashes.
    CREATE TABLE pairing_codes (
        position INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        -- Lowercase hex SHA-256 of the domain-separated canonical pairing code.
        code_hash TEXT NOT NULL UNIQUE,
        -- Unix time in milliseconds.
        minted_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        -- Device id of the principal that minted it, or NULL when minted by a local client.
        minted_by TEXT REFERENCES devices (id),
        wrong_attempts INTEGER NOT NULL DEFAULT 0,
        -- Unix time in milliseconds when used to pair a Device, or NULL.
        used_at INTEGER,
        -- Unix time in milliseconds when revoked, or NULL.
        revoked_at INTEGER
    ) STRICT;
    CREATE INDEX pairing_codes_by_minter
        ON pairing_codes (minted_by)
        WHERE minted_by IS NOT NULL;
",
    "
    -- Cached model lists and effort levels per Harness profile (#767).
    CREATE TABLE model_lists (
        profile TEXT PRIMARY KEY,
        -- The Harness id the cached list belongs to, or empty when only sign-in state exists.
        harness TEXT NOT NULL DEFAULT '',
        -- SHA-256 fingerprint of launch-affecting profile settings when `models` was read.
        fingerprint TEXT,
        -- Harness version string reported when `models` was read, if known.
        harness_version TEXT,
        -- JSON array of `stead_harness::HarnessModel`, or NULL if no list has been read yet.
        models TEXT,
        -- The Harness's default model id, if known.
        default_model TEXT,
        -- Unix time in milliseconds when `models` was read, or NULL if none yet.
        read_at INTEGER,
        -- Sanitized `ModelListError` JSON from the latest failed read, if any.
        last_error TEXT,
        -- Monotonically increasing counter incremented each time a sign-in invalidates this
        -- profile, so an in-flight read cannot erase a sign-in that completed while it ran.
        sign_in_generation INTEGER NOT NULL DEFAULT 0,
        -- Number of sign-in Terminals currently open for this profile; non-zero on startup means
        -- Steady crashed mid-sign-in and the profile must be invalidated during recovery.
        active_sign_ins INTEGER NOT NULL DEFAULT 0,
        -- Set to 1 after a sign-in so the next `model_list` re-reads from the Harness while
        -- keeping the previous list if that read fails.
        invalidated INTEGER NOT NULL DEFAULT 0
    ) STRICT;
",
    "
    -- Whether Stead's injected MCP server is available to this Harness session (`SteadMcpState`
    -- as JSON), readable by Steady and workflow steps (#171).
    ALTER TABLE harness_sessions ADD COLUMN stead_mcp TEXT;
",
    "
    -- Stead's instructions tracking per Harness session (#498):
    -- `instructions_fingerprint` holds the fingerprint of the text Claude snapshotted
    -- for this session (`NULL` when unknown, such as migrated or pre-migration sessions).
    -- `instructions_compacted_at_seq` holds the Thread log seq at which a compaction last changed
    -- or established `instructions_fingerprint`, so a Claude Rewind or Fork cutting at or before
    -- that seq invalidates the stored fingerprint.
    -- `process_instructions_fingerprint` holds the effective fingerprint of the currently running
    -- process, so compaction and live session switches can update `instructions_fingerprint`.
    -- `prompt_instructions` holds JSON `PromptInstructions` for ACP sessions without native
    -- `Capability::SystemPrompt` so prompt-borne delivery is not repeated across restarts.
    ALTER TABLE harness_sessions ADD COLUMN instructions_fingerprint TEXT;
    ALTER TABLE harness_sessions ADD COLUMN instructions_compacted_at_seq INTEGER;
    ALTER TABLE harness_sessions ADD COLUMN process_instructions_fingerprint TEXT;
    ALTER TABLE harness_sessions ADD COLUMN prompt_instructions TEXT;
",
    "
    -- Waiting Workflow agent step output slot per Thread, read and written by the `submit_output`
    -- MCP tool (#291). At most one step awaits output on a Thread at a time. `run_id` omits a
    -- foreign key to match the other `workflow_*` tables.
    CREATE TABLE workflow_agent_outputs (
        thread_id TEXT PRIMARY KEY REFERENCES threads (id),
        run_id TEXT NOT NULL,
        step TEXT NOT NULL,
        -- JSON Schema that `submit_output({value})` validates against.
        output_schema TEXT NOT NULL,
        -- Last accepted JSON value (`null` is `\"null\"`), or NULL before any valid submission.
        submitted_value TEXT,
        -- Unix time in milliseconds when `submitted_value` was accepted, or NULL.
        submitted_at INTEGER
    ) STRICT;
",
    "
    -- pi project trust (#451):
    -- `projects.pi_trust` stores Stead's per-Project trust decision (1 = trusted, 0 = untrusted,
    -- NULL = undecided / fall back to pi's `trust.json`).
    -- `worktrees.holds_fork_pr` marks a Worktree checked out for a fork's PR (#319), which always
    -- launches pi with `--no-approve` even in a trusted Project.
    -- `threads.waiting_project_trust` holds the Project id a pi Thread is waiting for a trust
    -- decision on, so `outbox::wants_process` holds back launching until decided.
    ALTER TABLE projects ADD COLUMN pi_trust INTEGER;
    ALTER TABLE worktrees ADD COLUMN holds_fork_pr INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE threads ADD COLUMN waiting_project_trust TEXT;
",
    "
    -- How full the context window of each Thread's own agent is (#1116), as `ContextUsage` JSON on
    -- the wire, and the `context_usage` item of its log that says so: the latest that has no scope
    -- and wasn't rewound. Both are NULL when there is none.
    ALTER TABLE threads ADD COLUMN context_usage TEXT;
    ALTER TABLE threads ADD COLUMN context_usage_item TEXT;
    WITH
    rewound AS MATERIALIZED (
        SELECT thread_id, entry ->> '$.body.item_id' AS item_id
        FROM thread_log
        WHERE entry ->> '$.body.patch.type' = 'mark_rewound'
    ),
    -- With `max`, SQLite takes the other columns from the row that has it.
    latest AS MATERIALIZED (
        SELECT thread_id, max(seq) AS seq,
            entry ->> '$.body.item.id' AS item_id,
            entry ->> '$.body.item.used_tokens' AS used_tokens,
            entry ->> '$.body.item.window_tokens' AS window_tokens
        FROM thread_log
        WHERE entry ->> '$.body.item.type' = 'context_usage'
            AND entry ->> '$.body.item.scope' IS NULL
            AND (thread_id, entry ->> '$.body.item.id') NOT IN (SELECT thread_id, item_id FROM rewound)
        GROUP BY thread_id
    ),
    -- What the last report since then said, which replaces both numbers.
    reported AS MATERIALIZED (
        SELECT thread_id, max(seq) AS seq,
            entry ->> '$.body.patch.used_tokens' AS used_tokens,
            entry ->> '$.body.patch.window_tokens' AS window_tokens
        FROM thread_log
        WHERE entry ->> '$.body.patch.type' = 'set_context_usage'
            AND (thread_id, entry ->> '$.body.item_id') IN (SELECT thread_id, item_id FROM latest)
        GROUP BY thread_id
    )
    UPDATE threads SET
        context_usage_item = now.item_id,
        context_usage = json_object(
            'used_tokens', now.used_tokens,
            'window_tokens', now.window_tokens
        )
    FROM (
        SELECT latest.thread_id, latest.item_id,
            iif(reported.seq IS NULL, latest.used_tokens, reported.used_tokens) AS used_tokens,
            iif(reported.seq IS NULL, latest.window_tokens, reported.window_tokens)
                AS window_tokens
        FROM latest LEFT JOIN reported ON reported.thread_id = latest.thread_id
    ) AS now
    WHERE threads.id = now.thread_id;
",
];

/// Runs the `migrations` the database at `path` hasn't had, all in one transaction, after
/// backing it up. A database that has had none is new, and isn't backed up.
pub fn run(connection: &mut Connection, path: &Path, migrations: &[&str]) -> Result<(), OpenError> {
    let known = migrations.len();
    let found: usize = connection.pragma_query_value(None, "user_version", |row| {
        row.get::<_, u32>(0).map(|version| version as usize)
    })?;
    if found > known {
        return Err(OpenError::NewerSchema { found, known });
    }
    if found == known {
        return Ok(());
    }
    if found > 0 {
        back_up(connection, path, found)?;
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for migration in &migrations[found..] {
        transaction.execute_batch(migration)?;
    }
    transaction.pragma_update(None, "user_version", known as u32)?;
    transaction.commit()?;
    tracing::info!(from = found, to = known, "migrated the database");
    Ok(())
}

/// Copies the database at `path` to `<path>.bak-<version>`, and deletes all but the last
/// [`KEPT_BACKUPS`] backups.
fn back_up(connection: &Connection, path: &Path, version: usize) -> Result<(), OpenError> {
    // Renamed once it's whole, so a crash never leaves half a backup under the real name.
    let partial = beside(path, ".bak.partial");
    remove_if_present(&partial)?;
    create_private_file(&partial)?;
    connection.backup("main", &partial, NO_PROGRESS)?;
    let backup = beside(path, &format!(".bak-{version}"));
    fs::rename(&partial, &backup)?;
    tracing::info!(backup = %backup.display(), "backed up the database");

    let mut older = backups(path)?;
    older.retain(|(_, other)| *other != version);
    older.sort_by_key(|&order| Reverse(order));
    for (_, version) in older.into_iter().skip(KEPT_BACKUPS - 1) {
        remove_if_present(&beside(path, &format!(".bak-{version}")))?;
    }
    Ok(())
}

/// When each backup of the database at `path` was made, and its version.
fn backups(path: &Path) -> io::Result<Vec<(SystemTime, usize)>> {
    let prefix = beside(path, ".bak-");
    let prefix = prefix.file_name().and_then(|name| name.to_str());
    let directory = path.parent().map_or_else(PathBuf::new, Path::to_owned);
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let version = name
            .to_str()
            .zip(prefix)
            .and_then(|(name, prefix)| name.strip_prefix(prefix)?.parse().ok());
        if let Some(version) = version {
            found.push((entry.metadata()?.modified()?, version));
        }
    }
    Ok(found)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A historical schema version must be a literal prefix, such as `&MIGRATIONS[..7]`. One counted
/// back from the end names a later version with each migration that's added, so the test that
/// opens it silently stops testing its upgrade.
#[cfg(test)]
mod tests {
    use proc_macro2::{Delimiter, TokenStream, TokenTree};

    use super::*;

    /// The lines of the Rust `source` that subtract from `MIGRATIONS.len()`. It reads tokens, so
    /// it passes over comments and string literals but looks inside macro calls.
    fn subtractions(source: &str) -> Vec<usize> {
        let mut lines = Vec::new();
        find_in(source.parse().expect("Rust that lexes"), &mut lines);
        lines
    }

    /// Where the count is among the tokens between a pair of delimiters.
    #[derive(Clone, Copy, PartialEq)]
    enum Inside {
        /// They are the count and nothing else.
        Count,
        /// They start with the count, as the first of several arguments.
        CountFirst,
        Elsewhere,
    }

    /// Whether the method or function `name` subtracts.
    fn is_sub(name: &str) -> bool {
        name == "sub" || name.ends_with("_sub")
    }

    /// Adds to `lines` those of the subtractions in `stream`, and says where the count is in it.
    fn find_in(stream: TokenStream, lines: &mut Vec<usize>) -> Inside {
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        let texts: Vec<String> = tokens.iter().map(ToString::to_string).collect();
        let text = |at: usize| texts.get(at).map_or("", String::as_str);
        let only_path_before = |at: usize| {
            tokens[..at].iter().all(|token| match token {
                TokenTree::Ident(_) => true,
                TokenTree::Punct(punct) => punct.as_char() == ':',
                _ => false,
            })
        };
        // Whether the `>` at `close` ends a turbofish, as in `pending::<u32>`.
        let ends_turbofish = |close: usize| {
            let mut depth = 0;
            for at in (0..=close).rev() {
                match text(at) {
                    "<" => depth -= 1,
                    // Not the end of a `->` or a `=>`.
                    ">" if !matches!(text(at.wrapping_sub(1)), "-" | "=") => depth += 1,
                    _ => {}
                }
                if depth == 0 {
                    return at >= 2 && text(at - 1) == ":" && text(at - 2) == ":";
                }
            }
            false
        };
        // Whether a binary `-` takes away what starts at `at`, its path included.
        let is_taken_away = |mut at: usize| {
            while at >= 3 && text(at - 1) == ":" && text(at - 2) == ":" {
                at -= 3;
            }
            at >= 2
                && text(at - 1) == "-"
                // After another operator, the `-` would be a negation.
                && match &tokens[at - 2] {
                    TokenTree::Punct(punct) => punct.as_char() == '?',
                    _ => true,
                }
        };
        let mut inside = Inside::Elsewhere;
        for (at, token) in tokens.iter().enumerate() {
            // Where the expression that is the count starts and ends.
            let (start, mut end) = match token {
                TokenTree::Group(group) => {
                    let found = find_in(group.stream(), lines);
                    if group.delimiter() != Delimiter::Parenthesis {
                        continue;
                    }
                    let before = at.checked_sub(1).map_or("", text);
                    let is_call = match at.checked_sub(1).map(|before| &tokens[before]) {
                        Some(TokenTree::Ident(_)) => {
                            !["break", "if", "in", "match", "mut", "return", "while"]
                                .contains(&before)
                        }
                        Some(TokenTree::Punct(_)) => before == ">" && ends_turbofish(at - 1),
                        _ => false,
                    };
                    // As in `usize::checked_sub(MIGRATIONS.len(), 1)`.
                    if found == Inside::CountFirst && is_sub(before) {
                        lines.push(token.span().start().line);
                    }
                    // Another function's result, given the count, isn't the count.
                    let is_conversion = before == "from" || before == "try_from";
                    if found != Inside::Count || is_call && !is_conversion {
                        continue;
                    }
                    (if is_conversion { at - 1 } else { at }, at + 1)
                }
                TokenTree::Ident(name)
                    if name == "MIGRATIONS"
                        && text(at + 1) == "."
                        && text(at + 2) == "len"
                        && text(at + 3) == "()" =>
                {
                    (at, at + 4)
                }
                _ => continue,
            };
            // Skips what converts the count.
            loop {
                end += match (text(end), text(end + 1)) {
                    ("as", _) => 2,
                    ("?", _) => 1,
                    (".", "into" | "try_into" | "unwrap" | "expect") => 3,
                    _ => break,
                };
            }
            if only_path_before(at) {
                let is_last = end == tokens.len() || end + 1 == tokens.len() && text(end) == ",";
                if is_last {
                    inside = Inside::Count;
                } else if text(end) == "," {
                    inside = Inside::CountFirst;
                }
            }
            // `total - count - 1` takes from `total - count`, not from the count. A method binds
            // tighter than the `-` before the count, so it does take from the count.
            let is_minus = text(end) == "-" && !is_taken_away(start);
            if is_minus || text(end) == "." && is_sub(text(end + 1)) {
                lines.push(token.span().start().line);
            }
        }
        inside
    }

    #[test]
    fn subtracting_from_the_migration_count_is_found() {
        for source in [
            "fn f() { open(&MIGRATIONS[..MIGRATIONS.len() - 1]); }",
            "fn f() { MIGRATIONS.len().saturating_sub(1); }",
            "fn f() { MIGRATIONS.len().checked_sub(1); }",
            "fn f() { database::MIGRATIONS\n    .len()\n    .wrapping_sub(1); }",
            "fn f() { assert_eq!(version, MIGRATIONS.len() - 1); }",
            "fn f() { (MIGRATIONS.len()) - 1; }",
            "fn f() { MIGRATIONS.len() as u32 - 1; }",
            "fn f() { (database::MIGRATIONS.len() as u32).checked_sub(1); }",
            "fn f() { u32::try_from(MIGRATIONS.len()).unwrap() - 1; }",
            "fn f() -> R { Ok(i64::try_from(MIGRATIONS.len())? - 1) }",
            "fn f() { MIGRATIONS.len().try_into().expect(\"fits\") - 1; }",
            "fn f() { MIGRATIONS.len().sub(1); }",
            "fn f() { match x { Some(_) => (MIGRATIONS.len() as u32) - 1 } }",
            "fn f() { v > (MIGRATIONS.len() as u32) - 1; }",
            "fn f() -> u32 { return (MIGRATIONS.len()) - 1; }",
            "fn f() { usize::saturating_sub(MIGRATIONS.len(), 1); }",
            "fn f() { Sub::sub(database::MIGRATIONS.len(), 1); }",
            "fn f() { total - MIGRATIONS.len().saturating_sub(1); }",
        ] {
            assert!(!subtractions(source).is_empty(), "{source}");
        }
        let lines = "fn f() {\n    MIGRATIONS.len() - 1;\n\n    MIGRATIONS.len() - 2;\n}";
        assert_eq!(subtractions(lines), [2, 4]);
    }

    #[test]
    fn other_uses_of_the_migrations_pass() {
        for source in [
            "fn f() { open(&MIGRATIONS[..7]); }",
            "fn f() { let version = MIGRATIONS.len(); }",
            "fn f() { (MIGRATIONS.len() + 1, total - MIGRATIONS.len()); }",
            "fn f() { later.len() - 1; }",
            "fn f() { pending(MIGRATIONS.len()) - 1; }",
            "fn f() { x.pending::<u32>(MIGRATIONS.len()).saturating_sub(1); }",
            "fn f() { pending::<Vec<u32>>(MIGRATIONS.len()) - 1; }",
            "fn f() { total - MIGRATIONS.len() - 1; }",
            "fn f() { total? - database::MIGRATIONS.len() as u32 - 1; }",
            "fn f() { total - u32::try_from(MIGRATIONS.len()).unwrap() - 1; }",
            "fn f() { total.saturating_sub(MIGRATIONS.len()); }",
            "// MIGRATIONS.len() - 1\nfn f() {}",
            "/* /* MIGRATIONS.len() - 1 */ */ fn f() {}",
            "/// MIGRATIONS.len() - 1\nfn f() {}",
            r#"fn f() { "MIGRATIONS.len() - 1"; }"#,
            r##"fn f() { r#"a " MIGRATIONS.len() - 1"#; }"##,
        ] {
            assert_eq!(subtractions(source), [0; 0], "{source}");
        }
    }

    #[test]
    fn no_source_of_this_crate_subtracts_from_the_migration_count() {
        fn collect(directory: &Path, found: &mut Vec<String>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let source = fs::read_to_string(&path).unwrap();
                    let lines = subtractions(&source);
                    found.extend(
                        lines
                            .iter()
                            .map(|line| format!("{}:{line}", path.display())),
                    );
                }
            }
        }
        let mut found = Vec::new();
        for directory in ["src", "tests"] {
            collect(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join(directory),
                &mut found,
            );
        }
        assert!(
            found.is_empty(),
            "Pin a literal prefix, such as `&MIGRATIONS[..N]`, instead of subtracting from \
             `MIGRATIONS.len()`, which names a later schema version once a migration is added:\n{}",
            found.join("\n")
        );
    }
}
