//! The output of a tool call, as the Harnesses that speak in content blocks report it.

use serde_json::Value;

/// The text of a tool's output, which is a string or an array of blocks.
pub(crate) fn output_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| block.get("text")?.as_str())
                .collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}
