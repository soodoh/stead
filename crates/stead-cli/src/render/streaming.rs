//! Markdown that is still streaming in, as Markdown that is complete, so that what shows of it
//! already looks the way it will.

use std::ops::Range;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use super::markdown::OPTIONS;

/// `text` without the lines at its end that don't show yet: one that is only a marker so far, and
/// a row of a table that isn't complete. A table shows from its first row on.
pub(super) fn settled(mut text: &str) -> &str {
    loop {
        let is_complete = text.ends_with('\n');
        let lines = text.strip_suffix('\n').unwrap_or(text);
        let start = lines.rfind('\n').map_or(0, |at| at + 1);
        let line = lines[start..].trim_start_matches([' ', '\t', '>']);
        let is_held = if line.contains('|') {
            match last_block(text) {
                Last::Code => false,
                Last::Table { rows } => !is_complete || rows == 0,
                // Until the line below its head is there, a table isn't one.
                Last::Other => line.starts_with('|'),
            }
        } else {
            !is_complete && !lines[start..].trim().is_empty() && is_marker(line)
        };
        if !is_held {
            return text;
        }
        text = &text[..start];
    }
}

/// The block that a text ends in.
enum Last {
    Code,
    Table {
        /// How many rows it has below its head.
        rows: usize,
    },
    Other,
}

fn last_block(text: &str) -> Last {
    let mut last = Last::Other;
    for event in Parser::new_ext(text, OPTIONS) {
        match (event, &mut last) {
            (Event::Start(Tag::CodeBlock(_)), _) => last = Last::Code,
            (Event::Start(Tag::Table(_)), _) => last = Last::Table { rows: 0 },
            (Event::Start(Tag::TableRow), Last::Table { rows }) => *rows += 1,
            (Event::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::Item), _) => {
                last = Last::Other;
            }
            _ => {}
        }
    }
    last
}

/// Whether there is nothing on a line yet but what makes it a heading, an item, a rule or a fence.
fn is_marker(line: &str) -> bool {
    let line = line.trim_end();
    let after_number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let item = if after_number.len() < line.len() {
        after_number.strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '*', '+'])
    };
    let text = item.unwrap_or(line).trim_start();
    matches!(text, "[" | "[x" | "[X" | "[ ]" | "[x]" | "[X]")
        || text.chars().all(|c| "#-*+_=`~:".contains(c))
}

/// `text` with what is open in its last paragraph closed: bold text and code. A single `*` or `_`
/// is as often a part of the text, as in `*.rs`, so it waits for the one that closes it.
pub(super) fn closed(mut text: String) -> String {
    let mut end = text.trim_end().len();
    if text[end..].matches('\n').count() > 1 {
        // The paragraph is complete, so its markers are only text.
        return text;
    }
    let mut closing = String::new();
    for at in left_as_text(&text) {
        let marker = &text[at.clone()];
        let is_code = marker.starts_with('`');
        if !is_code && marker != "**" {
            continue;
        }
        if at.end == end {
            if end == text.len() {
                // What it opens is still to come.
                end = text[..at.start].trim_end().len();
            }
            break;
        }
        // As in `2 ** 3`, `a**b` and `**/*.rs`.
        let is_apart = text[at.end..].starts_with(|c: char| c.is_whitespace() || c == '/')
            || text[..at.start].ends_with(|c: char| c.is_ascii_alphanumeric());
        if is_code || !is_apart {
            closing.insert_str(0, marker);
        }
        if is_code {
            break;
        }
    }
    text.truncate(end);
    text + &closing
}

/// The runs of markers in the last paragraph of `text` that the parser takes for text, since
/// nothing closes them.
fn left_as_text(text: &str) -> Vec<Range<usize>> {
    let mut markers: Vec<Range<usize>> = Vec::new();
    let mut is_code = false;
    for (event, at) in Parser::new_ext(text, OPTIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                markers.clear();
                is_code = true;
            }
            Event::End(TagEnd::CodeBlock) => is_code = false,
            Event::Start(
                Tag::Paragraph | Tag::Heading { .. } | Tag::Item | Tag::Table(_) | Tag::TableCell,
            )
            | Event::End(TagEnd::Table)
            | Event::Rule => markers.clear(),
            Event::Text(_) if !is_code => {
                for (offset, c) in text[at.clone()].char_indices() {
                    let start = at.start + offset;
                    if !"*`".contains(c) {
                        continue;
                    }
                    match markers.last_mut() {
                        Some(last) if last.end == start && text[last.clone()].ends_with(c) => {
                            last.end += 1;
                        }
                        _ if text[..start].ends_with('\\') => {}
                        _ => markers.push(start..start + 1),
                    }
                }
            }
            _ => {}
        }
    }
    markers
}
