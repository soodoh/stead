//! Images and PDFs as Messages API content blocks.

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::json;

use crate::command::Attachment;

/// Encodes a file as a content block, if its media type has one.
pub(super) fn native(media_type: &str, contents: &[u8]) -> Option<Attachment> {
    let block_type = match media_type {
        "image/gif" | "image/jpeg" | "image/png" | "image/webp" => "image",
        "application/pdf" => "document",
        _ => return None,
    };
    let block = json!({
        "type": block_type,
        "source": {
            "type": "base64",
            "media_type": media_type,
            "data": BASE64_STANDARD.encode(contents),
        },
    });
    Some(Attachment::native_with_media_type(media_type, block))
}
