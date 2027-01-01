//! The output of a tool call, as the Harnesses that speak in content blocks report it.

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::{Map, Value};

use crate::event::ToolImage;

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

/// Takes the images out of a tool's result, which is an array of blocks or has one as its
/// `content`. Their blocks stay, without the data, and so does any other copy of an image in the
/// result. One whose data isn't base64 is left out.
pub(crate) fn take_images(result: &mut Value) -> Vec<ToolImage> {
    let blocks = match &*result {
        Value::Array(blocks) => Some(blocks),
        result => result.get("content").and_then(Value::as_array),
    };
    let images = blocks
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "image")
        .filter_map(|block| {
            // Claude has the data in a `source`, and pi in the block itself, as MCP does.
            let data = block["source"]["data"].as_str().or(block["data"].as_str());
            let data = BASE64_STANDARD.decode(data?).ok()?;
            Some(ToolImage { data })
        })
        .collect();
    strip_image_data(result);
    images
}

/// Removes the data of every image in `json`, wherever it is, in the forms that Harnesses and MCP
/// servers have them: an object with the data, which says that it is an image.
pub fn strip_image_data(json: &mut Value) {
    match json {
        Value::Array(values) => values.iter_mut().for_each(strip_image_data),
        Value::Object(fields) => {
            if is_image(fields) {
                for data in ["data", "blob", "base64"] {
                    fields.remove(data);
                }
            }
            fields.values_mut().for_each(strip_image_data);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Whether the type or media type of an object is an image's.
fn is_image(fields: &Map<String, Value>) -> bool {
    let types = ["type", "media_type", "mimeType", "mime_type"];
    let mut types = types.iter().filter_map(|key| fields.get(*key)?.as_str());
    types.any(|it| it == "image" || it.starts_with("image/"))
}
