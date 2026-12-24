//! What an item says, as it was written, which is what copying it gives. Find looks through what
//! shows of it instead.

use stead_protocol::thread_log::{Item, ItemKind, TodoStatus};

use super::tool_calls::Call;

/// What an item says, if it says anything.
pub(crate) fn item_text(item: &Item) -> Option<String> {
    let text = match &item.kind {
        ItemKind::UserMessage { text, .. }
        | ItemKind::AssistantMessage { text }
        | ItemKind::Reasoning { text }
        | ItemKind::Plan { text }
        | ItemKind::Notice { text, .. } => text.clone(),
        ItemKind::ToolCall { output, .. } => {
            let call = Call::of(item)?.in_words();
            match output.trim_end() {
                "" => call,
                output => format!("{call}\n{output}"),
            }
        }
        ItemKind::ApprovalRequest { .. } => Call::of(item)?.in_words(),
        ItemKind::Question { prompts, .. } => {
            let prompts = prompts.iter().map(|prompt| {
                let choices = prompt.choices.iter();
                let choices = choices.map(|choice| format!("\n- {}", choice.label));
                format!("{}{}", prompt.text, choices.collect::<String>())
            });
            prompts.collect::<Vec<_>>().join("\n\n")
        }
        ItemKind::TodoList { todos } => {
            let todos = todos.iter().map(|todo| {
                let mark = match todo.status {
                    TodoStatus::Completed => "x",
                    _ => " ",
                };
                format!("- [{mark}] {}", todo.text)
            });
            todos.collect::<Vec<_>>().join("\n")
        }
        ItemKind::SubagentStarted { description, .. } => description.clone(),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}
