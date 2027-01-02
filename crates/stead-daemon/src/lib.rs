//! Steady, Stead's headless daemon, behind the `steady` binary. It owns Threads, Terminals,
//! Projects, workflows and settings.
//!
//! - [`paths`]: where Steady keeps its files, by XDG or under `STEAD_HOME`;
//! - [`serve`]: `steady serve`, the foreground daemon;
//! - [`service`]: `steady service install|uninstall|status`, systemd/launchd user units;
//! - [`lock`]: the single-instance lock;
//! - [`start`]: `steady start`, which detaches a `steady serve`;
//! - [`stop`]: `steady stop [--all]`, clean shutdown with `stopped_on_request` and holder teardown;
//! - [`hold`]: `steady hold`, which detaches a holder for one child;
//! - [`listener`]: the Unix socket listener and its peer-uid check;
//! - [`web`]: the network listener, with `/ws` and `/pair`;
//! - [`connections`]: the open connections, each running the protocol's server session;
//! - [`session`]: what those sessions reach Steady through, and the requests it answers;
//! - [`settings`]: `steady.toml`, its schema, its hot reload and its edits, and the secret store;
//! - [`threads`]: the requests on Threads;
//! - [`needs_you`]: what waits on the user, and its Environment index records;
//! - [`notifications`]: notification facts emitted by Steady;
//! - [`terminals`]: Terminals, PTY holders, sizing, palette propagation and Restart;
//! - [`text_generation`]: one-shot text generation over a short-lived pipe holder;
//! - [`titles`]: automatic Thread titles, single refinement, fallback and regeneration;
//! - [`view_activity`]: in-memory tracking of open Views across connected clients;
//! - [`workflows`]: loading the user's Workflows from their folder, and following it;
//! - [`worktrees`]: where new Threads work, and making, setting up and naming Worktrees;
//! - [`checkpoints`]: hidden git-ref checkpoints, safe file Rewind, cleanup and unified diffs;
//! - [`file_search`]: fuzzy path matching over a Project or Worktree honouring `.gitignore`;
//! - [`directory_suggest`]: zoxide's git repositories that aren't Projects yet;
//! - [`git_status`]: live git status Environment index records and fetch-while-viewed;
//! - [`forge`]: GitHub: the pull requests and issues that Threads are linked to;
//! - [`projects`]: Projects, git repository resolution and remote URLs;
//! - [`project_trust`]: per-Project pi trust detection, `trust.json` lookup, and launch gating;
//! - [`quota`]: multi-source quota collection and staleness tracking;
//! - [`profile`]: the Harness profiles;
//! - [`harness_list`]: which Harnesses are installed, and in which version;
//! - [`model_list`]: cached models and effort levels per Harness profile;
//! - [`harnesses`]: the running Harnesses, each a process in a holder;
//! - [`handoff`]: starting a Harness session where another can't go on;
//! - [`database`]: the SQLite database, its migrations and its single writer;
//! - [`devices`]: paired Devices, pairing codes, pairing links and throttled last-seen tracking;
//! - [`diagnostics`]: the `doctor` report, the holders' processes and `holder_kill`;
//! - [`keep_awake`]: keeping the machine awake while an agent works;
//! - [`attachments`]: the files that clients upload for their messages;
//! - [`random`]: fresh ids and nonces;
//! - [`startup`]: the ordered recovery start;
//! - [`upgrade`]: replacing this Steady with another in place;
//! - [`usage_limits`]: usage-limit resume requests, durable reset timers and retries;
//! - [`usage_report`]: Cost & tokens aggregation over per-Turn usage records;
//! - [`model_options`]: which model options a Harness has, and what they can be set to;
//! - [`mapper`]: Harness events mapped into Thread log entries;
//! - [`mcp`]: Steady's caller-bound MCP server, tool registry, call policy and link frames;
//! - [`prices`]: the bundled model price table;
//! - [`migration`]: bringing in the Harness sessions that Steady didn't start;
//! - [`t3_store`]: T3 Code's store, read for Migration's metadata overlay;
//! - [`logging`]: JSON-lines logs rotated by size;
//! - [`build`]: the build identity `steady --build` prints.
#![deny(missing_docs)]

pub mod attachments;
pub mod build;
pub mod checkpoints;
pub mod connections;
pub mod database;
pub mod devices;
pub mod diagnostics;
pub mod directory_suggest;
pub mod file_search;
pub mod forge;
pub mod git_status;
pub mod handoff;
pub mod harness_list;
pub mod harnesses;
pub mod hold;
pub mod keep_awake;
pub mod listener;
pub mod lock;
pub mod logging;
pub mod mapper;
pub mod mcp;
pub mod migration;
pub mod model_list;
pub mod model_options;
pub mod needs_you;
pub mod notifications;
pub mod paths;
pub mod prices;
pub mod profile;
pub mod project_trust;
pub mod projects;
pub mod quota;
pub mod random;
pub mod serve;
pub mod service;
pub mod session;
pub mod settings;
pub mod start;
pub mod startup;
pub mod stop;
pub mod t3_store;
pub mod terminals;
pub mod text_generation;
pub mod threads;
pub mod titles;
pub mod upgrade;
pub mod usage_limits;
pub mod usage_report;
pub mod view_activity;
pub mod web;
pub mod workflows;
pub mod worktrees;

/// Multiplexer environment variables stripped from processes Steady launches (ADR 0004), so a
/// child never mistakes itself for a pane in the user's outer multiplexer.
pub(crate) const MULTIPLEXER_ENV_VARS: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SOCKET_PATH",
    "STY",
];
