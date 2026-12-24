//! Claude's todo list, which it keeps with one of two sets of tools: `TodoWrite`, which writes
//! the whole list, or the task tools, which change one task at a time.
//!
//! The session, Subagents included, shares one task list. Each agent has a `TodoWrite` list of
//! its own. A list is read from a call once it succeeds. The task tools don't repeat the list,
//! so after a restart it holds the tasks this process has seen, until Claude lists them.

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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Tasks(Vec<(String, TodoItem)>);

impl Tasks {
    fn items(&self) -> Vec<TodoItem> {
        self.0.iter().map(|(_, item)| item.clone()).collect()
    }

    fn set(&mut self, id: String, item: TodoItem) {
        match self.0.iter_mut().find(|(known, _)| *known == id) {
            Some((_, known)) => *known = item,
            None => self.0.push((id, item)),
        }
    }

    /// Applies what a successful call did, which `output` says and `result` holds in full for
    /// a call outside a Subagent.
    fn apply(&mut self, call: TodoCall, output: &str, result: Option<&Value>) {
        match call {
            TodoCall::Write(_) => {}
            TodoCall::Create { subject } => {
                let id = output
                    .strip_prefix("Task #")
                    .and_then(|rest| rest.split_once(" created successfully"));
                if let Some((id, _)) = id {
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
                if new_status.as_deref() == Some("deleted") {
                    self.0.retain(|(known, _)| *known != id);
                } else if let Some((_, item)) = self.0.iter_mut().find(|(known, _)| *known == id) {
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
                    self.0 = listed
                        .iter()
                        .filter_map(|task| {
                            Some((task["id"].as_str()?.to_owned(), item(task, "subject")?))
                        })
                        .collect();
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
        self.tasks.apply(call, output, result);
        let items = self.tasks.items();
        if items != before {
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
