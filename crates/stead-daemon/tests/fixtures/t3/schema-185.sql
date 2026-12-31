-- A synthetic T3 Code store at schema 185, for the T3 store reader's tests.
--
-- It holds only the tables, columns and payload fields the reader uses. Every id, title, path
-- and URL is made up. This repository is public, so never copy a row, or a value from a row,
-- of a real store into it. A quirk of a real store becomes a made-up case here.
--
-- T3's schema version is the highest `migration_id` it has applied. Between 164 (v0.1.17) and
-- 185 (v0.1.18), migrations 165-185 added indexes, triggers, search refreshes and columns on
-- tables the reader does not touch; none altered the tables, columns or payload fields read here.
-- Benign optional fields added by v0.1.18 (`lineage.workflowStep`, `pullRequests[].repositoryWebUrl`
-- and `pullRequests[].endedWatch`), plus the existing optional `forkedFrom.providerTurnId`, appear
-- on rows below so tests confirm they are ignored.

PRAGMA journal_mode = WAL;

CREATE TABLE effect_sql_migrations (
    migration_id INTEGER PRIMARY KEY NOT NULL,
    name VARCHAR(255) NOT NULL
);
INSERT INTO effect_sql_migrations VALUES (184, 'MadeUpEarlier'), (185, 'MadeUpLatest');

CREATE TABLE projection_projects (
    project_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workspace_root TEXT NOT NULL
);
INSERT INTO projection_projects VALUES
    ('project-acme', 'Acme Web', '/made-up/acme-web'),
    ('project-tools', 'Tools', '/made-up/tools');

CREATE TABLE workflow_runs (
    run_id TEXT PRIMARY KEY,
    ended_at TEXT
);
INSERT INTO workflow_runs VALUES
    ('run-done', '2030-01-02T00:00:00.000Z'),
    ('run-waiting', NULL);

CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    title TEXT NOT NULL,
    created_at TEXT NOT NULL,
    archived_at TEXT,
    deleted_at TEXT,
    payload_json TEXT NOT NULL
);

CREATE TABLE orchestration_v2_projection_provider_threads (
    provider_thread_id TEXT PRIMARY KEY,
    thread_id TEXT,
    driver TEXT,
    provider_instance_id TEXT,
    first_run_ordinal INTEGER,
    payload_json TEXT NOT NULL
);

-- A pinned thread in a Worktree, with two linked PRs. A PR T3 only saw on the branch
-- (`branchPullRequest`) is not a link.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-multi', 'project-acme', 'Add a login page', '2030-01-01T01:00:00.000Z', NULL, NULL,
     '{"worktreePath": "/made-up/worktrees/login", "branch": "feature/login",
       "pinnedAt": "2030-01-01T02:00:00.000Z", "settledOverride": null,
       "lineage": {"parentThreadId": null, "relationshipToParent": null}, "forkedFrom": null,
       "pullRequests": [
         {"host": "git.example.test", "repository": "acme/web", "number": 7,
          "url": "https://git.example.test/acme/web/pull/7",
          "repositoryWebUrl": "https://git.example.test/acme/web",
          "endedWatch": {"startedAt": "2030-01-01T01:10:00.000Z", "passed": true}},
         {"host": "git.example.test", "repository": "acme/api", "number": 12,
          "url": "https://git.example.test/acme/api/pull/12"}],
       "branchPullRequest": {"repository": "acme/web", "number": 99,
          "url": "https://git.example.test/acme/web/pull/99"}}');

-- It used Claude, then agy. Rows are inserted out of order on purpose.
INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('pt-multi-second', 'thread-multi', 'antigravity', 'antigravity', 2,
     '{"createdAt": "2030-01-01T01:30:00.000Z",
       "nativeThreadRef": {"nativeId": "agy-conversation-second"}}'),
    ('pt-multi-first', 'thread-multi', 'claudeAgent', 'claudeAgent', 1,
     '{"createdAt": "2030-01-01T01:00:00.000Z",
       "nativeThreadRef": {"nativeId": "claude-session-first"}}'),
    -- Quirk: a second row for the same native session, which never ran.
    ('pt-multi-first-again', 'thread-multi', 'claudeAgent', 'claudeAgent', NULL,
     '{"createdAt": "2030-01-01T00:59:00.000Z",
       "nativeThreadRef": {"nativeId": "claude-session-first"}}'),
    -- Quirk: a provider thread that never got a native session.
    ('pt-multi-unstarted', 'thread-multi', 'claudeAgent', 'claudeAgent', NULL,
     '{"createdAt": "2030-01-01T01:40:00.000Z", "nativeThreadRef": null}');

-- Quirk: most Subagent threads have no provider thread. Their `forkedFrom` is the node that
-- spawned them, which is not a Fork.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-subagent', 'project-acme', 'Look for the form', '2030-01-01T03:00:00.000Z', NULL, NULL,
     '{"worktreePath": "/made-up/worktrees/login", "branch": "feature/login",
       "lineage": {"parentThreadId": "thread-multi", "relationshipToParent": "subagent"},
       "forkedFrom": {"type": "node", "nodeId": "node-spawn"}}'),
    ('thread-subagent-own', 'project-acme', 'Check the styles', '2030-01-01T04:00:00.000Z', NULL,
     NULL,
     '{"worktreePath": null, "branch": null,
       "lineage": {"parentThreadId": "thread-multi", "relationshipToParent": "subagent"},
       "forkedFrom": {"type": "node", "nodeId": "node-spawn-own"}}');
INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('pt-subagent-own', 'thread-subagent-own', 'antigravity', 'antigravity', 1,
     '{"createdAt": "2030-01-01T04:00:00.000Z",
       "nativeThreadRef": {"nativeId": "agy-conversation-child"}}');

-- A Fork at a Run of another thread, and a Fork of a provider thread.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-fork', 'project-acme', 'Add a login page fork', '2030-01-01T05:00:00.000Z', NULL,
     NULL,
     '{"worktreePath": null,
       "lineage": {"parentThreadId": "thread-multi", "relationshipToParent": "fork"},
       "forkedFrom": {"type": "run", "threadId": "thread-multi", "runId": "run-of-multi"}}'),
    ('thread-provider-fork', 'project-tools', 'Try another way', '2030-01-01T06:00:00.000Z', NULL,
     NULL,
     '{"worktreePath": null,
       "lineage": {"parentThreadId": null, "relationshipToParent": null},
       "forkedFrom": {"type": "provider_thread", "providerThreadId": "pt-multi-first",
         "providerTurnId": "turn-1"}}');
INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('pt-fork', 'thread-fork', 'claudeAgent', 'claudeAgent', 1,
     '{"createdAt": "2030-01-01T05:00:00.000Z",
       "nativeThreadRef": {"nativeId": "claude-session-fork"}}'),
    ('pt-provider-fork', 'thread-provider-fork', 'codex', 'codex', 1,
     '{"createdAt": "2030-01-01T06:00:00.000Z",
       "nativeThreadRef": {"nativeId": "codex-thread-fork"}}');

-- Workflow threads: one whose Run has ended and one whose Run goes on.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-flow-ended', 'project-tools', 'Triage', '2030-01-01T07:00:00.000Z', NULL, NULL,
     '{"worktreePath": null, "lineage": {"parentThreadId": null, "workflowStep": true},
       "forkedFrom": null, "workflowRun": {"runId": "run-done", "workflow": "triage"}}'),
    ('thread-flow-live', 'project-tools', 'Implement', '2030-01-01T08:00:00.000Z', NULL, NULL,
     '{"worktreePath": null, "lineage": {"parentThreadId": null, "workflowStep": true},
       "forkedFrom": null, "workflowRun": {"runId": "run-waiting", "workflow": "implement"}}');

-- T3 has two ways to be done with a thread: settling it (quirk: by far the common one) and
-- its hidden archive. A thread kept active by hand is neither.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-settled', 'project-tools', 'Fix a typo', '2030-01-01T09:00:00.000Z', NULL, NULL,
     '{"worktreePath": null, "settledOverride": "settled",
       "settledAt": "2030-01-02T00:00:00.000Z"}'),
    ('thread-archived', 'project-tools', 'Old idea', '2030-01-01T10:00:00.000Z',
     '2030-01-02T00:00:00.000Z', NULL, '{"worktreePath": null, "settledOverride": null}'),
    ('thread-kept-active', 'project-tools', 'Keep this', '2030-01-01T11:00:00.000Z', NULL, NULL,
     '{"worktreePath": null, "settledOverride": "active"}');

-- A deleted thread is not a thread any more.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-deleted', 'project-tools', 'Never mind', '2030-01-01T12:00:00.000Z', NULL,
     '2030-01-02T00:00:00.000Z', '{"worktreePath": null}');
INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('pt-deleted', 'thread-deleted', 'claudeAgent', 'claudeAgent', 1,
     '{"createdAt": "2030-01-01T12:00:00.000Z",
       "nativeThreadRef": {"nativeId": "claude-session-deleted"}}');

-- Sessions under an ACP instance, whose Harness only the settings name, and under a provider
-- Stead has no Harness for.
INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-acp', 'project-tools', 'Ask Copilot', '2030-01-01T13:00:00.000Z', NULL, NULL,
     '{"worktreePath": null}'),
    ('thread-cursor', 'project-tools', 'Ask Cursor', '2030-01-01T14:00:00.000Z', NULL, NULL,
     '{"worktreePath": null}');
INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('pt-acp', 'thread-acp', 'acpRegistry', 'copilot-work', 1,
     '{"createdAt": "2030-01-01T13:00:00.000Z",
       "nativeThreadRef": {"nativeId": "copilot-session"}}'),
    ('pt-cursor', 'thread-cursor', 'cursor', 'cursor', 1,
     '{"createdAt": "2030-01-01T14:00:00.000Z",
       "nativeThreadRef": {"nativeId": "cursor-session"}}');
