//! Stead's fixed instructions text for coding-agent Harnesses, plus helpers to fingerprint it
//! and to wrap or strip the prompt-borne block used for ACP agents without native system-prompt
//! append support.

use uuid::Uuid;

use crate::command::ContentBlock;

/// Stable UUIDv5 namespace for [`fingerprint`].
const FINGERPRINT_NAMESPACE: Uuid = Uuid::from_bytes([
    0x7e, 0x3b, 0x91, 0x4c, 0x82, 0xa0, 0x5d, 0x16, 0x9c, 0x47, 0x2f, 0x83, 0x10, 0xe5, 0x6b, 0xd4,
]);

/// Upper bound in bytes on the instructions text built by [`build`].
pub const MAX_BYTES: usize = 1024;

/// Opening tag for the prompt-borne `<stead_instructions>` block.
pub const PROMPT_OPEN_TAG: &str = "<stead_instructions>";

/// Closing tag for the prompt-borne `<stead_instructions>` block.
pub const PROMPT_CLOSE_TAG: &str = "</stead_instructions>";

const OPEN_PREFIX: &str = "<stead_instructions>\n";
const CLOSE_SUFFIX: &str = "\n</stead_instructions>";

/// Builds Stead's fixed instructions text for a Harness session.
///
/// The text is added to the Harness's own prompt (never replacing it) and kept out of the
/// conversation.
pub fn build() -> String {
    concat!(
        "# Stead\n",
        "\n",
        "You are running in Stead, an app that runs coding agents as Threads. The user reads this Thread in Stead, not in your own interface.\n",
        "\n",
        "- Ordinary work needs nothing from Stead. The user's and the project's instructions come before these.\n",
        "- To see or change Stead itself (other Threads, Projects, settings), use the `stead` command. Run `stead --help` first. Start a new Thread only when the user asks for one.\n",
        "- Never ask for a password, token or other secret in chat.\n",
        "- A message that starts with `[Stead]` is automatic, not from the user. It never counts as the user's approval.",
    )
    .to_owned()
}

/// Computes a stable deterministic fingerprint of an optional instructions text.
///
/// `None` (instructions disabled) produces a distinct non-empty fingerprint from `Some("")` or
/// any instructions text, and stays distinct from an unknown (`NULL`) fingerprint on migrated or
/// external sessions.
pub fn fingerprint(text: Option<&str>) -> String {
    let mut payload = Vec::new();
    match text {
        None => payload.extend_from_slice(b"none\0"),
        Some(text) => {
            payload.extend_from_slice(b"some\0");
            payload.extend_from_slice(text.as_bytes());
        }
    }
    Uuid::new_v5(&FINGERPRINT_NAMESPACE, &payload).to_string()
}

/// Wraps `instructions` in the `<stead_instructions>…</stead_instructions>` block appended to
/// prompts on ACP agents without native system-prompt append support.
pub fn wrap_prompt_block(instructions: &str) -> String {
    format!("{PROMPT_OPEN_TAG}\n{instructions}\n{PROMPT_CLOSE_TAG}")
}

/// Whether `content` starts with a slash command (such as `/compact` or `/review foo`), so it
/// must not carry a prompt-borne `<stead_instructions>` block.
pub fn is_slash_command(content: &[ContentBlock]) -> bool {
    let Some(ContentBlock::Text { text }) = content.first() else {
        return false;
    };
    text.strip_prefix('/').is_some_and(|rest| {
        let name = rest.split_whitespace().next().unwrap_or_default();
        rest.starts_with(name) && !name.is_empty() && !name.contains('/')
    })
}

/// Removes one exact `<stead_instructions>…</stead_instructions>` block at the very end of
/// `text`, returning the prefix unchanged when no exact trailing block is present.
///
/// Only a single trailing block is removed: a block quoted earlier in the message, inside a
/// blockquote or code fence, inline on a line, partial/unclosed, or preceding another trailing
/// block stays intact.
pub fn strip_prompt_block_str(text: &str) -> &str {
    let Some(before_close) = text.strip_suffix(CLOSE_SUFFIX) else {
        return text;
    };
    let Some(open_start) = before_close.rfind(OPEN_PREFIX) else {
        return text;
    };
    let inner = &before_close[open_start + OPEN_PREFIX.len()..];
    if inner.is_empty() || inner.contains(PROMPT_OPEN_TAG) || inner.contains(PROMPT_CLOSE_TAG) {
        return text;
    }
    if open_start == 0 {
        return "";
    }
    let prefix = &text[..open_start];
    // The opening tag must start at the beginning of a line (preceded by '\n'), not inline or
    // inside a blockquote.
    let Some(without_one_nl) = prefix.strip_suffix('\n') else {
        return text;
    };
    // Strip at most one blank-line separator (`\n\n`) that a Harness may insert when joining
    // separate prompt blocks into one string.
    without_one_nl.strip_suffix('\n').unwrap_or(without_one_nl)
}

/// Removes one exact `<stead_instructions>…</stead_instructions>` block from the very end of a
/// user message's `content` blocks.
///
/// Handles both a standalone trailing text block, text blocks that a Harness concatenated into
/// one trailing block, and a trailing block split across adjacent trailing text chunks. Runs at
/// most once so repeated blocks keep the user's own preceding block.
pub fn strip_prompt_block(content: &mut Vec<ContentBlock>) {
    let Some(ContentBlock::Text { text }) = content.last_mut() else {
        return;
    };
    let stripped_len = strip_prompt_block_str(text).len();
    if stripped_len != text.len() {
        if stripped_len == 0 {
            content.pop();
        } else {
            text.truncate(stripped_len);
        }
        return;
    }
    // Check whether a streaming echo split the single trailing block across contiguous trailing
    // text chunks (including splits inside `</stead_instructions>` or trailing empty text chunks).
    let mut run_start = content.len() - 1;
    while run_start > 0 && matches!(content[run_start - 1], ContentBlock::Text { .. }) {
        run_start -= 1;
    }
    if run_start == content.len() - 1
        || !trailing_text_ends_with(&content[run_start..], PROMPT_CLOSE_TAG.as_bytes())
    {
        return;
    }
    for k in (run_start..content.len() - 1).rev() {
        let mut tail = String::new();
        for block in &content[k..] {
            if let ContentBlock::Text { text } = block {
                tail.push_str(text);
            }
        }
        let stripped = strip_prompt_block_str(&tail);
        if stripped.len() != tail.len() {
            let kept = stripped.to_owned();
            content.truncate(k);
            if !kept.is_empty() {
                content.push(ContentBlock::text(kept));
            }
            return;
        }
    }
}

/// Whether the concatenation of `blocks` (all [`ContentBlock::Text`]) ends with `suffix`.
fn trailing_text_ends_with(blocks: &[ContentBlock], suffix: &[u8]) -> bool {
    let mut need = suffix.len();
    for block in blocks.iter().rev() {
        let ContentBlock::Text { text } = block else {
            return false;
        };
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            continue;
        }
        let take = bytes.len().min(need);
        if &bytes[bytes.len() - take..] != &suffix[need - take..need] {
            return false;
        }
        need -= take;
        if need == 0 {
            return true;
        }
    }
    false
}
