//! Reading the JSON that Harnesses written in JavaScript produce.

use serde_json::Value;

/// Parses one JSON value, or returns `None` if the text isn't JSON.
pub(crate) fn parse(text: &[u8]) -> Option<Value> {
    serde_json::from_slice(text)
        .or_else(|_| serde_json::from_slice(&replace_lone_surrogates(text)))
        .ok()
}

/// Replaces escaped UTF-16 surrogates that have no partner with U+FFFD.
///
/// JavaScript writes one when text was cut in the middle of a pair, as when a long tool
/// output is truncated inside an emoji, and `serde_json` refuses the whole value for it.
fn replace_lone_surrogates(text: &[u8]) -> Vec<u8> {
    let escaped_unit = |at: usize| {
        let digits = text.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut fixed = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let length = match escaped_unit(at) {
            Some(0xD800..=0xDBFF) if matches!(escaped_unit(at + 6), Some(0xDC00..=0xDFFF)) => 12,
            Some(0xD800..=0xDFFF) => {
                fixed.extend_from_slice(b"\\ufffd");
                at += 6;
                continue;
            }
            // Any other escape, taken whole so that an escaped backslash can't look like the start of one.
            _ if text[at] == b'\\' => 2,
            _ => 1,
        };
        let end = text.len().min(at + length);
        fixed.extend_from_slice(&text[at..end]);
        at = end;
    }
    fixed
}
