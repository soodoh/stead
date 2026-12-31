# Stead

Stead drives every coding-agent **Harness** through one interface. Its daemon, **Steady**, keeps **Threads** and **Terminals** running independently of anything that shows them, on your machine or on your own server.

## Language

### Product

**Stead**:
The product: the `stead` terminal client (TUI and CLI) together with its daemon, **Steady**, which can also serve a web UI. It is pronounced "sted", as in _homestead_.
_Avoid_: hame (the old name), the wrapper, the TUI (when you mean the whole product)

**Steady**:
Stead's headless daemon, the `steady` binary, one per **Environment**. It owns **Threads**, **Terminals**, **Projects**, workflows, and settings, and has no UI beyond the optional web UI it can serve.
_Avoid_: server (ambiguous with the machine), backend, the runtime

**Environment**:
One running **Steady** together with the machine, credentials, and state it owns.
_Avoid_: host, remote

**Route**:
One way for a client to reach an **Environment**, such as over SSH or over the network at an address. An Environment can have several routes, tried in order.
_Avoid_: connection, endpoint, transport

**Device**:
One install of a Stead client that has been paired with an **Environment**, so it can reach that Environment over the network. A device can be revoked at any time.
_Avoid_: token

**Serving Environment**:
The **Environment** whose **Steady** served the web UI a browser has loaded.
_Avoid_: home, primary, hub

### Agents

**Harness**:
A third-party coding-agent program that Stead drives, such as Claude Code, Codex, Antigravity, pi, or FreeHand.
_Avoid_: provider, agent (when you mean the program), CLI

**Harness profile**:
A named configuration for launching one **Harness**, with its own binary, arguments, environment, home directory, credentials, and model preferences. Every **Thread** runs under exactly one profile at a time, and one harness can have several.
_Avoid_: provider instance, instance, account

**Model option**:
A switch or choice that a **Harness** offers for some of its models, such as fast mode or ultracode. Effort, access level and plan mode are separate settings of a **Thread**.
_Avoid_: model setting, service tier (unless you mean a provider's own term)

**Harness session**:
A **Harness**'s own record of one conversation, kept in that harness's own storage.
_Avoid_: transcript (when you mean the record itself)

**Thread**:
A conversation with an agent that **Steady** runs through a **Harness profile**. Over its life it may use several **Harness sessions**, but exactly one is current at a time.
_Avoid_: session (that is the **Harness session**), chat

**Turn**:
One round of a **Thread**'s agent working, until the **Harness** stops and waits for the user. A message starts it, or the Harness itself, such as when **Background work** ends.
_Avoid_: exchange, request, round

**Background work**:
Work a **Harness** keeps running for a **Thread** after the **Turn** that started it has moved on or ended, such as a command or a **Subagent**. It ends with the Harness's process at the latest, and its end may start a new Turn.
_Avoid_: background task

**Thread log**:
**Steady**'s own complete record of everything that happened in a **Thread**, across every **Harness session** it used. It is what Stead shows and searches.
_Avoid_: history (when you mean the record of a **Thread**)

**Continuation key**:
What two **Harness profiles** must share for a **Thread** to switch between them and keep its current **Harness session**: the same **Harness** and the same home directory.
_Avoid_: compatibility

**Handoff**:
Starting a new **Harness session** for a **Thread** by giving it a budgeted digest of the **Thread log**, used when the current **Harness session** cannot be continued, forked or rewound natively.
_Avoid_: conversion, transfer

**Fork**:
Starting a new **Thread** from a chosen point in another **Thread**'s **Thread log**. The new Thread remembers where it came from.
_Avoid_: branch, clone, copy

**Side chat**:
A **Fork** that shares its parent's **Worktree**, for asking something without adding to the parent's conversation.
_Avoid_: aside, sub-thread

**Rewind**:
Taking a **Thread** back to an earlier point in its conversation, and optionally restoring its working-tree files from hidden checkpoints. Everything after that point stays in the **Thread log**, marked as rewound, rather than being deleted.
_Avoid_: undo, rollback, revert

**Migration**:
Bringing the **Harness sessions** on one machine that Stead did not start into Stead as **Threads**, each session exactly once. The sessions stay where they are, and what T3 Code knew about them (titles, Projects, and which sessions and **Subagents** form one thread) decides which Thread each one joins.
_Avoid_: import (when you mean bringing in a **Harness session**), T3 import

**Subagent**:
A helper agent that a **Harness** starts during a **Thread**'s turn. It belongs to its parent **Thread** rather than being one, yet it can be opened, watched live, searched, and talked to through its parent **Thread**.
_Avoid_: child thread, sidechain

**Delegated thread**:
A **Thread** that another Thread started to do one task, given only that task and none of its parent's history. It remembers its parent, and it can be opened and messaged like any other Thread.
_Avoid_: subtask

**Fresh session**:
Starting a new **Harness session** for a **Thread** without carrying any context into it. Earlier conversation stays visible in the **Thread** but never reaches the new session.
_Avoid_: clear, reset, new chat

### Thread lifecycle

**Pin**:
Keeping an active **Thread** at the top of its list until it is unpinned. A pinned **Thread** is never archived on its own, and pinning an archived Thread makes it active again.
_Avoid_: favourite, star

**Archive**:
Marking a **Thread** as done, by hand or automatically once it goes quiet or its work ends. An archived **Thread** leaves the active list and keeps no **Terminals** or **Background work**, but stays searchable, and a new message makes it active again.
_Avoid_: settle, close, complete, hide, delete (deleting removes the **Thread** for good)

**Owned pull request**:
A pull request that a **Thread** exists to deliver or review, so the Thread is archived once it merges or closes. Every other pull request linked to the Thread is only context.
_Avoid_: linked pull request (when you mean an owned one)

**Draft**:
Text written in a **Thread**'s composer but not yet sent, with its **Attachments**, kept per Thread. A new Thread with no message yet is an empty draft.
_Avoid_: unsent message, pending prompt

**Pending message**:
A message sent while a **Turn** runs, or queued while the agent waits for the answer to a question, that the agent hasn't read yet, whether **Steady** still holds it or the **Harness** has it.
_Avoid_: queued message (when the **Harness** already has it)

**Attachment**:
A file the user adds to a message, or an image a tool returns, that **Steady** keeps with the **Thread**.
_Avoid_: upload

**Suggested reply**:
A next message that Stead offers in an empty composer. It is never sent unless the user accepts it.
_Avoid_: prompt suggestion, autocomplete

**Needs you**:
Everything waiting on the user before work can go on: a workflow's question, a **Run** that ran out of retries, and a **Thread**'s approval request, question or **Secret request**, each answerable from any device. A broken settings file is there too until it is fixed, though work goes on with the last good settings, and so are **Workflows** that **Steady** refuses to load, though the last good ones stay active.
_Avoid_: inbox (that is the **View** that shows it), notifications

**Secret request**:
A **Thread**'s request for a value that only the user has and that must stay out of the conversation, such as a password or token. Only the user can answer it, and the **Thread log** records that it was answered but never the value.
_Avoid_: secret card, credential prompt

### Automation

**Workflow**:
A script that **Steady** runs to do work over time without the user present. It can start agents, wait, ask the user through **Needs you**, and remember things in the **Store**.
_Avoid_: job, pipeline, automation (when you mean one workflow)

**Run**:
One execution of a **Workflow**, optionally identified by a key, which keeps the version of the Workflow it started with unless the user moves it to the newest one, and survives **Steady** restarting. An error that the Workflow doesn't handle pauses it for a later retry, and once retries run out it waits in **Needs you**.
_Avoid_: execution

**Step**:
A named unit of work inside a **Run** whose result **Steady** records, so it is never done twice.
_Avoid_: activity, task, action

**Trigger**:
A rule that starts a **Run** on its own, either repeatedly at an interval or daily at a local time.
_Avoid_: schedule, cron, scheduled task

**Pool**:
A named limit on how many **Runs** may do a piece of work at once. Waiting **Runs** take their turn in order, and a Run may hold its place across several **Steps**.
_Avoid_: lock, semaphore, queue

**Store**:
**Steady**'s durable key-value memory, shared by every **Workflow**.
_Avoid_: database, state, cache

### Workspace

**Project**:
A repository on one **Environment** that **Threads** and **Terminals** belong to. Projects on several Environments whose repositories share a remote are shown together.
_Avoid_: workspace (the **Multiplexer**'s term), repo (when you mean the Stead object)

**Project root**:
A directory on an **Environment** whose git repositories **Steady** adds as **Projects** automatically, including ones that appear later. Removing a Project found this way excludes its path rather than deleting it.
_Avoid_: projects directory, workspace folder

**Worktree**:
A git worktree of a **Project**'s repository that **Steady** created for one or more **Threads**. Steady removes it once those Threads are done with it.
_Avoid_: task folder, checkout (when you mean a worktree)

**Terminal**:
A shell or other program in a PTY that **Steady** owns. It keeps running when every **View** of it closes, except a popup or sign-in Terminal, which **Steady** ends after 10 minutes with no **View**.
_Avoid_: console

**Open items**:
The **Threads** and **Terminals** a **Project** currently has open, and how each Thread arranges its Terminals in **Tabs** and **Panes**, which **Steady** keeps and shares with every **Device**. Closing a **View** never removes an item; only an explicit close of the item does.
_Avoid_: layout

**View**:
What `stead` or the web UI shows of one **Steady** object or page: a **Thread**'s conversation, a **Subagent**, a **Terminal**, or a page such as **Needs you**. Closing it never stops the object, except that closing a popup, or stopping the full-screen View of a sign-in Terminal, closes its **Terminal**.
_Avoid_: client, screen

**Tab**:
One of the top-level surfaces a **Thread** has in `stead`. The conversation tab holds the conversation and one optional terminal **Pane**; each terminal tab holds one or more Panes of **Terminals**.
_Avoid_: window

**Pane**:
A region of a **Tab** that shows one **View**. A Tab splits into Panes vertically and horizontally.
_Avoid_: split

**Multiplexer**:
A general-purpose terminal workspace manager, such as herdr, tmux, or zellij. Stead doesn't integrate with one; its own **Tabs** and **Panes** exist only within one **Thread**, never across Threads or **Projects**.
_Avoid_: terminal manager
