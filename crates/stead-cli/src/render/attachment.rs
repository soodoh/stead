//! One-line rows for image and file Attachments in sent messages, tool calls and markdown.

use std::path::PathBuf;

use ratatui::style::Style;
use stead_protocol::request::MAX_ATTACHMENT_LEN;
use stead_protocol::thread_log::{Attachment, ImageDimensions, ToolAttachment};

use super::rows::{LINK, Row, cut};
use crate::app::{FileTarget, Hit};
use crate::opener::LocalImage;
use crate::text::{byte_size, media_type_label, one_line};

/// Formats an image summary line such as `Image 1 · PNG · 1512×982 · 340 KB`.
pub(super) fn image_summary(
    label: &str,
    media_type: &str,
    dimensions: Option<ImageDimensions>,
    size: u64,
) -> String {
    let mut parts = vec![one_line(label), media_type_label(media_type)];
    if let Some(dimensions) = dimensions {
        parts.push(format!("{}×{}", dimensions.width, dimensions.height));
    }
    parts.push(byte_size(size));
    parts.join(" · ")
}

/// Formats a non-image file summary line such as `report.pdf · PDF · 50 KB`.
pub(super) fn file_summary(name: &str, media_type: &str, size: u64) -> String {
    let parts = [
        one_line(name),
        media_type_label(media_type),
        byte_size(size),
    ];
    parts.join(" · ")
}

/// Formats a tool image that Steady did not store. Only claims it is over 10 MiB when its byte
/// size exceeds [`MAX_ATTACHMENT_LEN`].
pub(super) fn left_out_summary(number: usize, media_type: &str, size: u64) -> String {
    let reason = if size > MAX_ATTACHMENT_LEN as u64 {
        "not stored (over 10 MiB)"
    } else {
        "not stored"
    };
    let parts = [
        format!("Image {number}"),
        media_type_label(media_type),
        byte_size(size),
        reason.to_owned(),
    ];
    parts.join(" · ")
}

/// A clickable row for an Attachment on a user message.
pub(super) fn message_row(attachment: &Attachment, image_number: &mut usize, width: usize) -> Row {
    match attachment {
        Attachment::Content(stored) if stored.media_type.starts_with("image/") => {
            *image_number += 1;
            let text = image_summary(
                &format!("Image {image_number}"),
                &stored.media_type,
                stored.dimensions,
                stored.size,
            );
            let target = FileTarget::Stored(stored.content_ref.clone());
            cut(&text, LINK, width).on_click(Some(Hit::OpenFile(target)))
        }
        Attachment::Content(stored) => {
            let text = file_summary(&stored.name, &stored.media_type, stored.size);
            let target = FileTarget::Stored(stored.content_ref.clone());
            cut(&text, LINK, width).on_click(Some(Hit::OpenFile(target)))
        }
        Attachment::Path { path } => {
            let target = FileTarget::Path(PathBuf::from(path));
            cut(path, LINK, width).on_click(Some(Hit::OpenFile(target)))
        }
    }
}

/// A row for an image returned by a tool call.
pub(super) fn tool_row(attachment: &ToolAttachment, number: usize, width: usize) -> Row {
    match attachment {
        ToolAttachment::Content(stored) => {
            let text = image_summary(
                &format!("Image {number}"),
                &stored.media_type,
                stored.dimensions,
                stored.size,
            );
            let target = FileTarget::Stored(stored.content_ref.clone());
            cut(&text, LINK, width).on_click(Some(Hit::OpenFile(target)))
        }
        ToolAttachment::LeftOut { media_type, size } => {
            let text = left_out_summary(number, media_type, *size);
            cut(&text, Style::new().dim(), width)
        }
    }
}

/// A row for a local markdown image written by the agent.
pub(super) fn local_image_row(alt: &str, dest: &str, image: &LocalImage, width: usize) -> Row {
    let alt = alt.trim();
    match image {
        LocalImage::Found {
            path,
            media_type,
            dimensions,
            size,
        } => {
            let label = if !alt.is_empty() {
                alt.to_owned()
            } else {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| dest.to_owned())
            };
            let text = image_summary(&label, media_type, *dimensions, *size);
            let target = FileTarget::Path(path.clone());
            cut(&text, LINK, width).on_click(Some(Hit::OpenFile(target)))
        }
        LocalImage::Missing => {
            let text = if alt.is_empty() {
                format!("{} · missing", one_line(dest))
            } else {
                format!("{} · missing ({})", one_line(alt), one_line(dest))
            };
            cut(&text, Style::new().dim(), width)
        }
        LocalImage::Unreadable(reason) => {
            let text = if alt.is_empty() {
                format!("{} · unreadable ({})", one_line(dest), one_line(reason))
            } else {
                format!(
                    "{} · unreadable ({}: {})",
                    one_line(alt),
                    one_line(dest),
                    one_line(reason)
                )
            };
            cut(&text, Style::new().dim(), width)
        }
    }
}
