//! Text for people, shared by the CLI's output and the TUI: names for wire values, content
//! made safe for a terminal, and wrapping by display width.

use std::ops::Range;

use serde_json::Value;
use stead_protocol::thread_log::{InterruptReason, ItemKind, ItemStatus, TurnOutcome};
use stead_protocol::{Timestamp, Ulid};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// `word` as one word of a command line, for a POSIX shell and for fish alike.
pub(crate) fn shell_quoted(word: &str) -> String {
    let mut quoted = String::from("'");
    for character in word.chars() {
        match character {
            // Between quotes, only fish would take it for an escape.
            '\\' => quoted.push_str(r"'\\'"),
            '\'' => quoted.push_str(r"'\''"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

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

/// When something was created, which its id says if it is a ULID.
pub(crate) fn created_at(id: &str) -> Option<Timestamp> {
    let id: Ulid = id.parse().ok()?;
    // The first 48 of a ULID's 128 bits are the time.
    Timestamp::from_unix_millis(i64::try_from(id.to_u128() >> 80).ok()?)
}

/// A time in milliseconds as people say it, such as `7s` or `1m 05s`.
pub(crate) fn duration(millis: i64) -> String {
    let seconds = millis.max(0) / 1000;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, seconds) => format!("{minutes}m {seconds:02}s"),
        (hours, minutes, _) => format!("{hours}h {minutes:02}m"),
    }
}

/// `count` of something, such as `1 file` or `2 files`.
pub(crate) fn counted(count: usize, one: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{count} {one}{ending}")
}

/// A file size in binary units, such as `10 B`, `340 KB`, `1.5 MB` or `11 MB`.
pub(crate) fn byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        return format!("{bytes} B");
    }
    let kb = (u128::from(bytes) + 512) / u128::from(KIB);
    if bytes < MIB && kb < 1024 {
        return format!("{kb} KB");
    }
    let tenths = (u128::from(bytes) * 10 + u128::from(MIB / 2)) / u128::from(MIB);
    if tenths.is_multiple_of(10) {
        format!("{} MB", tenths / 10)
    } else {
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

/// A short user-facing label for a media type, such as `PNG`, `PDF`, `text` or `binary`.
pub(crate) fn media_type_label(media_type: &str) -> String {
    let base = media_type.split(';').next().unwrap_or(media_type).trim();
    match base {
        "image/png" => "PNG".to_owned(),
        "image/jpeg" => "JPEG".to_owned(),
        "image/gif" => "GIF".to_owned(),
        "image/webp" => "WEBP".to_owned(),
        "image/tiff" => "TIFF".to_owned(),
        "image/avif" => "AVIF".to_owned(),
        "image/heic" => "HEIC".to_owned(),
        "image/bmp" => "BMP".to_owned(),
        "image/svg+xml" => "SVG".to_owned(),
        "application/pdf" => "PDF".to_owned(),
        "text/plain" => "text".to_owned(),
        "text/markdown" => "Markdown".to_owned(),
        "application/json" => "JSON".to_owned(),
        "application/octet-stream" => "binary".to_owned(),
        other => one_line(other),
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

/// `text` with a stand-in for every character that a terminal acts on or that can't be seen,
/// newlines and tabs apart. Unlike [`printable`], it leaves nothing out, for text that the user has
/// to know all of.
pub(crate) fn exact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            // Unicode has a picture of each of these, such as `␛`.
            '\0'..='\u{1f}' => out.extend(char::from_u32(0x2400 + u32::from(c))),
            '\u{7f}' => out.push('␡'),
            c if c.is_control() || is_invisible(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

/// Whether a character shows nothing, or changes the order of those around it: those that Unicode
/// has as `Default_Ignorable_Code_Point`, its line separators and its annotation marks.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// [`printable`] text on one line.
pub(crate) fn one_line(text: &str) -> String {
    printable(text).replace(['\n', '\t'], " ")
}

/// Where `query` is in `text`, without overlaps. It ignores case unless the query has a capital.
pub(crate) fn matches_of(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    if query.chars().any(char::is_uppercase) {
        let found = text.match_indices(query);
        return found.map(|(at, it)| at..at + it.len()).collect();
    }
    let is_same = |(a, b): (char, char)| a.to_lowercase().eq(b.to_lowercase());
    let length = query.chars().count();
    let mut found: Vec<Range<usize>> = Vec::new();
    for (at, _) in text.char_indices() {
        if found.last().is_some_and(|last| at < last.end) {
            continue;
        }
        let rest = &text[at..];
        let pairs = rest.chars().zip(query.chars());
        let same = pairs.take_while(|pair| is_same(*pair)).count();
        if same == length {
            let end = rest.char_indices().nth(length);
            found.push(at..end.map_or(text.len(), |(end, _)| at + end));
        }
    }
    found
}

/// How a tab shows, since a terminal cell can't hold one.
pub(crate) const TAB: &str = "    ";

/// [`printable`] text as lines at most `width` columns wide, broken like [`wrap_line`] breaks them.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let text = printable(text).replace('\t', TAB);
    let rows = text.split('\n').flat_map(|line| {
        let rows = wrap_line(line, width).into_iter();
        rows.map(|row| line[row].to_owned())
    });
    rows.collect()
}

/// Where the rows of `line` are, each at most `width` columns wide. It breaks at spaces, and only
/// breaks inside a word that is wider than a row. Indentation stays, and the spaces a row ends at
/// are in none.
pub(crate) fn wrap_line(line: &str, width: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut end_row = |start: usize, end: usize| {
        rows.push(start..start + line[start..end].trim_end().len());
        end
    };
    // Where the row starts, how wide it is so far, and where the next word starts.
    let (mut start, mut used, mut at) = (0, 0, 0);
    for word_and_space in line.split_inclusive(' ') {
        let word = word_and_space.trim_end_matches(' ');
        if used + word.width() > width && !line[start..at].trim_start().is_empty() {
            start = end_row(start, at);
            used = 0;
        }
        if used + word.width() > width {
            for (offset, grapheme) in word.grapheme_indices(true) {
                if used + grapheme.width() > width && used > 0 {
                    start = end_row(start, at + offset);
                    used = 0;
                }
                used += grapheme.width();
            }
        } else {
            used += word.width();
        }
        // A space that the row has no room for doesn't count.
        if word.len() < word_and_space.len() && used < width {
            used += 1;
        }
        at += word_and_space.len();
    }
    end_row(start, line.len());
    rows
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

/// `line` cut to `width` columns like [`truncate`], but at its start, since a path's end says the
/// most.
pub(crate) fn truncate_start(line: &str, width: usize) -> String {
    if line.width() <= width {
        return line.to_owned();
    }
    let mut kept = line.len();
    let mut used = 0;
    for (at, grapheme) in line.grapheme_indices(true).rev() {
        if used + grapheme.width() >= width {
            break;
        }
        kept = at;
        used += grapheme.width();
    }
    let ellipsis = if width > 0 { "…" } else { "" };
    format!("{ellipsis}{}", &line[kept..])
}

/// Whether `text` is a web address and nothing else, so that a browser may be given it.
pub(crate) fn is_url(text: &str) -> bool {
    // There is no sentence around it, so its punctuation that isn't ASCII is its own.
    addresses(text, false).first() == Some(&(0..text.len()))
}

/// Where `text` has web addresses. The punctuation of the sentence around one isn't part of it.
pub(crate) fn urls(text: &str) -> Vec<Range<usize>> {
    addresses(text, true)
}

/// Where `text` has web addresses. If they are `in_a_sentence`, punctuation that isn't ASCII can end
/// them too.
fn addresses(text: &str, in_a_sentence: bool) -> Vec<Range<usize>> {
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
        let length = address_length(url, scheme.len(), in_a_sentence);
        from = start + length.max(scheme.len());
        if length > scheme.len() {
            urls.push(start..from);
        }
    }
    urls
}

/// How long the address at the start of `text` is, whose scheme takes its first `scheme` bytes. No
/// more than that means there is none.
pub(crate) fn address_length(text: &str, scheme: usize, in_a_sentence: bool) -> usize {
    let ends = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || "<>\"`".contains(c)
            || in_a_sentence && is_cjk_punctuation(c)
    };
    let mut url = &text[..text.find(ends).unwrap_or(text.len())];
    while url.len() > scheme
        && let Some(last) = url.chars().next_back()
    {
        let is_open = |open: char| url.matches(open).count() >= url.matches(last).count();
        let belongs = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => false,
            // An address can have these in it, but hardly ever at its end.
            c if is_typographic_punctuation(c) => !in_a_sentence,
            ')' => is_open('('),
            ']' => is_open('['),
            _ => true,
        };
        if belongs {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url.len()
}

/// Whether `c` is a curly quote, an ellipsis or an em dash.
pub(crate) fn is_typographic_punctuation(c: char) -> bool {
    matches!(c, '—' | '…' | '‘'..='”')
}

/// Whether `c` is Chinese, Japanese or full-width punctuation, after which these languages go on
/// without a space. The middle dot `・` isn't counted, as names in addresses have it.
fn is_cjk_punctuation(c: char) -> bool {
    matches!(
        c,
        '、' | '。'
            | '〈'..='】'
            | '〔'..='〟'
            | '！'..='／'
            | '：'..='＠'
            | '［'..='｀'
            | '｛'..='､'
    )
}

#[cfg(test)]
mod tests {
    use super::{
        byte_size, duration, exact, is_url, media_type_label, truncate, truncate_start, urls, wrap,
    };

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
    fn urls_end_before_cjk_and_full_width_punctuation() {
        for (text, address) in [
            ("请看 https://a.dev/x，然后继续", "https://a.dev/x"),
            ("请看 https://a.dev/x，", "https://a.dev/x"),
            ("见 https://a.dev/x。下一步", "https://a.dev/x"),
            ("见 https://a.dev/x。", "https://a.dev/x"),
            ("（https://a.dev/x）里", "https://a.dev/x"),
            ("（https://a.dev/x）", "https://a.dev/x"),
            ("「https://a.dev/x」を参照", "https://a.dev/x"),
            ("「https://a.dev/x」", "https://a.dev/x"),
            ("【https://a.dev/x】を参照", "https://a.dev/x"),
            ("【https://a.dev/x】", "https://a.dev/x"),
            ("《https://a.dev/x》を参照", "https://a.dev/x"),
            ("《https://a.dev/x》", "https://a.dev/x"),
            ("〔https://a.dev/x〕を参照", "https://a.dev/x"),
            ("〔https://a.dev/x〕", "https://a.dev/x"),
            ("｢https://a.dev/x｣を参照", "https://a.dev/x"),
            ("｢https://a.dev/x｣", "https://a.dev/x"),
            ("https://a.dev/x.。", "https://a.dev/x"),
            ("“https://a.dev/x”，然后", "https://a.dev/x"),
            ("https://a.dev/x……", "https://a.dev/x"),
            ("https://a.dev/x——", "https://a.dev/x"),
        ] {
            let found: Vec<_> = urls(text).into_iter().map(|at| &text[at]).collect();
            assert_eq!(found, [address], "{text}");
        }
        let text = "https://a.dev/x、https://b.dev";
        assert_eq!(urls(text), [0..15, 18..31]);
    }

    #[test]
    fn urls_keep_letters_and_what_is_inside_them() {
        for address in [
            "https://a.dev/é/",
            "https://a.dev/日本語/ページ",
            "https://a.dev/アルベルト・アインシュタイン",
            "https://a.dev/Rock’n’Roll",
        ] {
            let found: Vec<_> = urls(address).into_iter().map(|at| &address[at]).collect();
            assert_eq!(found, [address]);
        }
    }

    #[test]
    fn a_whole_address_may_have_any_punctuation_that_is_not_ascii() {
        for address in [
            "https://a.dev/wiki/東京（曖昧さ回避）",
            "https://a.dev/wiki/はい。",
            "https://a.dev/wiki/…",
        ] {
            assert!(is_url(address), "{address}");
        }
        assert!(!is_url("https://a.dev/x， and more"));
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
        assert_eq!(wrap("two  spaces   three", 6), ["two", "spaces", "three"]);
        assert_eq!(wrap("    verylongword", 6), ["    ve", "rylong", "word"]);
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
    fn exact_text_shows_what_a_terminal_would_act_on() {
        assert_eq!(exact("a\tb\nc"), "a\tb\nc");
        assert_eq!(exact("\u{1b}]0;x\u{7}\r\u{7f}y"), "␛]0;x␇␍␡y");
        assert_eq!(exact("\u{9b}1m\u{202e}é"), "\\u{9b}1m\\u{202e}é");
        assert_eq!(exact("a\u{3164}\u{fe0f}"), "a\\u{3164}\\u{fe0f}");
    }

    #[test]
    fn a_duration_has_at_most_two_units() {
        assert_eq!(duration(-5), "0s");
        assert_eq!(duration(59_999), "59s");
        assert_eq!(duration(65_000), "1m 05s");
        assert_eq!(duration(3_600_000), "1h 00m");
        assert_eq!(duration(90_061_000), "25h 01m");
    }

    #[test]
    fn truncate_marks_what_it_cuts() {
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(truncate("longer", 5), "long…");
        assert_eq!(truncate("日本語", 4), "日…");
        assert_eq!(truncate("any", 0), "");
        assert_eq!(truncate_start("short", 5), "short");
        assert_eq!(truncate_start("src/lib.rs", 7), "…lib.rs");
        assert_eq!(truncate_start("日本語", 4), "…語");
        assert_eq!(truncate_start("any", 0), "");
    }

    #[test]
    fn byte_size_uses_binary_units_with_clean_rounding() {
        assert_eq!(byte_size(0), "0 B");
        assert_eq!(byte_size(10), "10 B");
        assert_eq!(byte_size(1023), "1023 B");
        assert_eq!(byte_size(1024), "1 KB");
        assert_eq!(byte_size(51_200), "50 KB");
        assert_eq!(byte_size(348_160), "340 KB");
        assert_eq!(byte_size(1_048_575), "1 MB");
        assert_eq!(byte_size(1_048_576), "1 MB");
        assert_eq!(byte_size(1_572_864), "1.5 MB");
        assert_eq!(byte_size(10_485_760), "10 MB");
        assert_eq!(byte_size(11_534_336), "11 MB");
    }

    #[test]
    fn media_type_label_formats_known_and_unknown_types() {
        assert_eq!(media_type_label("image/png"), "PNG");
        assert_eq!(media_type_label("image/jpeg; charset=utf-8"), "JPEG");
        assert_eq!(media_type_label("image/svg+xml"), "SVG");
        assert_eq!(media_type_label("application/pdf"), "PDF");
        assert_eq!(media_type_label("text/plain"), "text");
        assert_eq!(media_type_label("application/octet-stream"), "binary");
        assert_eq!(media_type_label("image/x-icon"), "image/x-icon");
    }
}
