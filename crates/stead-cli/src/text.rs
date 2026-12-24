//! Text for people, shared by the CLI's output and the TUI: names for wire values, content
//! made safe for a terminal, and wrapping by display width.

use std::ops::Range;

use serde_json::Value;
use stead_protocol::thread_log::{InterruptReason, ItemKind, ItemStatus, TurnOutcome};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// How a Turn ended, in words.
pub(crate) fn outcome_name(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Failed => "failed",
        TurnOutcome::Interrupted { reason } => match reason {
            InterruptReason::User => "interrupted (user)",
            InterruptReason::SteadyRestart => "interrupted (Steady restarted)",
            InterruptReason::HolderLost => "interrupted (holder lost)",
        },
    }
}

/// Where a tool call has got to, in words.
pub(crate) fn status_name(status: ItemStatus) -> String {
    wire_name(&status).replace('_', " ")
}

/// The name a unit variant has on the wire.
pub(crate) fn wire_name(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

/// The name of an item's kind, in words.
pub(crate) fn kind_name(kind: &ItemKind) -> String {
    match serde_json::to_value(kind) {
        Ok(Value::Object(fields)) => fields.get("type").map(wire_name),
        _ => None,
    }
    .unwrap_or_else(|| "unknown".to_owned())
    .replace('_', " ")
}

/// `text` without terminal escape sequences and control characters, newlines and tabs
/// apart. A sequence that hasn't finished is left out, so the result for a text that is
/// still streaming only ever grows.
pub(crate) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // A control sequence ends at its final byte.
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                // A string, such as a window title, ends at BEL or ESC \.
                Some(']' | 'P' | '^' | '_') => {
                    if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}')) == Some('\u{1b}') {
                        chars.next();
                    }
                }
                Some(' '..='/') => {
                    chars.find(|c| ('0'..='~').contains(c));
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// [`printable`] text on one line.
pub(crate) fn one_line(text: &str) -> String {
    printable(text).replace(['\n', '\t'], " ")
}

/// How a tab shows, since a terminal cell can't hold one.
pub(crate) const TAB: &str = "    ";

/// [`printable`] text as lines at most `width` columns wide. It breaks at spaces, and only
/// breaks inside a word that is wider than a line. Indentation stays.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in printable(text).replace('\t', TAB).split('\n') {
        let mut current = String::new();
        let mut used = 0;
        for word_and_space in line.split_inclusive(' ') {
            let word = word_and_space.trim_end_matches(' ');
            if used + word.width() > width && !current.trim_start().is_empty() {
                lines.push(end_line(&mut current));
                used = 0;
            }
            if used + word.width() > width {
                for grapheme in word.graphemes(true) {
                    if used + grapheme.width() > width && used > 0 {
                        lines.push(end_line(&mut current));
                        used = 0;
                    }
                    current.push_str(grapheme);
                    used += grapheme.width();
                }
            } else {
                current.push_str(word);
                used += word.width();
            }
            // A space that a line ends at isn't shown.
            if word.len() < word_and_space.len() && used < width {
                current.push(' ');
                used += 1;
            }
        }
        lines.push(end_line(&mut current));
    }
    lines
}

fn end_line(line: &mut String) -> String {
    let mut ended = std::mem::take(line);
    ended.truncate(ended.trim_end().len());
    ended
}

/// `line` cut to `width` columns, with an ellipsis if anything is missing.
pub(crate) fn truncate(line: &str, width: usize) -> String {
    if line.width() <= width {
        return line.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in line.graphemes(true) {
        // One column is for the ellipsis.
        if used + grapheme.width() >= width {
            break;
        }
        out.push_str(grapheme);
        used += grapheme.width();
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Whether `text` is a web address and nothing else, so that a browser may be given it.
pub(crate) fn is_url(text: &str) -> bool {
    urls(text).first() == Some(&(0..text.len()))
}

/// Where `text` has web addresses. The punctuation of the sentence around one isn't part of it.
pub(crate) fn urls(text: &str) -> Vec<Range<usize>> {
    let mut urls = Vec::new();
    let mut from = 0;
    while let Some(start) = text[from..].find("http").map(|at| from + at) {
        let url = &text[start..];
        let Some(scheme) = ["https://", "http://"]
            .into_iter()
            .find(|it| url.starts_with(it))
        else {
            from = start + "http".len();
            continue;
        };
        let ends = |c: char| c.is_whitespace() || c.is_control() || "<>\"`".contains(c);
        let mut url = &url[..url.find(ends).unwrap_or(url.len())];
        while let Some(last) = url.chars().next_back() {
            let is_open = |open: char| url.matches(open).count() >= url.matches(last).count();
            let belongs = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => false,
                ')' => is_open('('),
                ']' => is_open('['),
                _ => true,
            };
            if belongs {
                break;
            }
            url = &url[..url.len() - last.len_utf8()];
        }
        from = start + url.len().max(scheme.len());
        if url.len() > scheme.len() {
            urls.push(start..from);
        }
    }
    urls
}

#[cfg(test)]
mod tests {
    use super::{is_url, truncate, urls, wrap};

    #[test]
    fn urls_leave_out_the_punctuation_around_them() {
        let found = |text: &'static str| -> Vec<&str> {
            urls(text).into_iter().map(|at| &text[at]).collect()
        };
        assert_eq!(
            found("See https://a.dev/x?y=1#z, or (http://b.dev/c_(d)). Not http or https://."),
            ["https://a.dev/x?y=1#z", "http://b.dev/c_(d)"]
        );
        assert_eq!(
            found("[docs](https://a.dev/é/) <https://b.dev>"),
            ["https://a.dev/é/", "https://b.dev"]
        );
        assert!(is_url("https://a.dev"));
        for other in [
            "",
            "file:///etc/passwd",
            "-x https://a.dev",
            "https://a.dev x",
        ] {
            assert!(!is_url(other), "{other}");
        }
    }

    #[test]
    fn wrap_breaks_at_spaces_and_keeps_newlines_and_indentation() {
        assert_eq!(
            wrap("the quick brown fox\n\n  indented code", 10),
            ["the quick", "brown fox", "", "  indented", "code"]
        );
        assert_eq!(wrap("exactly10! next", 10), ["exactly10!", "next"]);
        assert_eq!(wrap("a\tb", 10), ["a    b"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn wrap_breaks_a_word_wider_than_a_line_by_display_width() {
        assert_eq!(wrap("go abcdefghij", 4), ["go", "abcd", "efgh", "ij"]);
        assert_eq!(wrap("日本語", 5), ["日本", "語"]);
        assert_eq!(wrap("日本", 1), ["日", "本"]);
    }

    #[test]
    fn wrap_leaves_out_escape_sequences_and_control_characters() {
        assert_eq!(wrap("\u{1b}[31mred\u{1b}[0m\u{7}", 10), ["red"]);
    }

    #[test]
    fn truncate_marks_what_it_cuts() {
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(truncate("longer", 5), "long…");
        assert_eq!(truncate("日本語", 4), "日…");
        assert_eq!(truncate("any", 0), "");
    }
}
