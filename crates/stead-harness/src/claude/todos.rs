//! Claude's todo list, which it keeps with one of two sets of tools: `TodoWrite`, which writes
//! the whole list, or the task tools, which change one task at a time.
//!
//! The session, Subagents included, shares one task list. Each agent has a `TodoWrite` list of
//! its own. A list is read from a call once it succeeds. The task tools don't repeat the list,
//! so once a call shows this process missed earlier tasks, no list is emitted until `TaskList`
//! supplies the whole one.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ClaudeAdapter;
use crate::event::{Anchor, EventKind, SubagentScope, TodoItem, TodoStatus};

/// A call that changes or reads a todo list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum TodoCall {
    Write(Vec<TodoItem>),
    Create {
        subject: String,
    },
    Update {
        id: String,
        subject: Option<String>,
        status: Option<String>,
    },
    List,
}

impl TodoCall {
    pub(super) fn of(tool_name: &str, input: &Value) -> Option<Self> {
        let text = |name: &str| input[name].as_str().map(str::to_owned);
        Some(match tool_name {
            "TodoWrite" => Self::Write(items(&input["todos"], "content")),
            "TaskCreate" => Self::Create {
                subject: text("subject")?,
            },
            "TaskUpdate" => Self::Update {
                id: text("taskId")?,
                subject: text("subject"),
                status: text("status"),
            },
            "TaskList" => Self::List,
            _ => return None,
        })
    }
}

fn status(name: &str) -> TodoStatus {
    match name {
        "in_progress" => TodoStatus::InProgress,
        "completed" => TodoStatus::Completed,
        _ => TodoStatus::Pending,
    }
}

/// The entries of a JSON list, whose text is in the `text` field.
fn items(list: &Value, text: &str) -> Vec<TodoItem> {
    let entries = list.as_array().into_iter().flatten();
    entries.filter_map(|entry| item(entry, text)).collect()
}

fn item(entry: &Value, text: &str) -> Option<TodoItem> {
    let status = status(entry["status"].as_str().unwrap_or_default());
    Some(TodoItem::new(entry[text].as_str()?, status))
}

/// The session's task list, as ids and entries in the order they were made.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Tasks {
    items: Vec<(String, TodoItem)>,
    /// Whether `items` holds every task the session has.
    complete: bool,
    /// The next numeric id this process expects `TaskCreate` to assign.
    next_id: u64,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            complete: true,
            next_id: 1,
        }
    }
}

impl Tasks {
    fn items(&self) -> Vec<TodoItem> {
        self.items.iter().map(|(_, item)| item.clone()).collect()
    }

    fn set(&mut self, id: String, item: TodoItem) {
        match self.items.iter_mut().find(|(known, _)| *known == id) {
            Some((_, known)) => *known = item,
            None => self.items.push((id, item)),
        }
    }

    /// Applies what a successful call did, which `output` says and `result` holds in full when
    /// Claude includes `tool_use_result` (it omits it from foreground Subagents' tool results).
    fn apply(&mut self, call: TodoCall, output: &str, result: Option<&Value>) {
        match call {
            TodoCall::Write(_) => {}
            TodoCall::Create { subject } => {
                let id = output
                    .strip_prefix("Task #")
                    .and_then(|rest| rest.split_once(" created successfully"));
                if let Some((id, _)) = id {
                    if let Ok(number) = id.parse::<u64>() {
                        if number > self.next_id {
                            self.complete = false;
                        }
                        self.next_id = self.next_id.max(number.saturating_add(1));
                    }
                    self.set(id.to_owned(), TodoItem::new(subject, TodoStatus::Pending));
                }
            }
            TodoCall::Update {
                id,
                subject,
                status: new_status,
            } => {
                // A task that isn't there is no error to Claude, only this other answer.
                if !output.starts_with("Updated task #") {
                    return;
                }
                let Some(position) = self.items.iter().position(|(known, _)| *known == id) else {
                    self.complete = false;
                    return;
                };
                if new_status.as_deref() == Some("deleted") {
                    self.items.remove(position);
                } else {
                    let (_, item) = &mut self.items[position];
                    if let Some(subject) = subject {
                        item.text = subject;
                    }
                    if let Some(new_status) = new_status {
                        item.status = status(&new_status);
                    }
                }
            }
            TodoCall::List => {
                if let Some(listed) = result.and_then(|result| result["tasks"].as_array()) {
                    self.items = listed
                        .iter()
                        .filter_map(|task| {
                            Some((task["id"].as_str()?.to_owned(), item(task, "subject")?))
                        })
                        .collect();
                    for (id, _) in &self.items {
                        if let Ok(number) = id.parse::<u64>() {
                            self.next_id = self.next_id.max(number.saturating_add(1));
                        }
                    }
                    self.complete = true;
                }
            }
        }
    }
}

impl ClaudeAdapter {
    /// Reports the todo list that a successful call leaves.
    pub(super) fn report_todos(
        &mut self,
        call: TodoCall,
        output: &str,
        result: Option<&Value>,
        scope: Option<&SubagentScope>,
        anchor: Option<&Anchor>,
    ) {
        if let TodoCall::Write(items) = call {
            return self.emit(scope, anchor, EventKind::TodoUpdated { items });
        }
        let before = self.tasks.items();
        let was_complete = self.tasks.complete;
        self.tasks.apply(call, output, result);
        let items = self.tasks.items();
        if self.tasks.complete && (!was_complete || items != before) {
            self.emit(None, anchor, EventKind::TodoUpdated { items });
        }
    }

    /// Empties the todo list, which a new session doesn't have. It may be one that this process
    /// never saw, or `TodoWrite`'s, which isn't kept.
    pub(super) fn clear_todos(&mut self) {
        self.tasks = Tasks::default();
        self.emit(None, None, EventKind::TodoUpdated { items: Vec::new() });
    }
}
