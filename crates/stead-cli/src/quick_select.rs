//! Quick select: what a key or two can copy or paste out of the lines on the screen. Lines go in,
//! and the matches on them, their labels and [`Outcome`]s come out.
//!
//! It works on any [`LineSource`], and nothing here touches a terminal or the app.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::{Range, RangeInclusive};

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Size;

use crate::copy_mode::{LineSource, Outcome, Position, Start, Unwrapped};
use crate::keymap::{HelpEntry, canonical, unnamed_keys};
use crate::text::address_length;

/// The keys of the home row, which labels are made of.
const HOME_ROW: [char; 9] = ['a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l'];

/// How many characters a git hash has.
const HASH_LENGTH: RangeInclusive<usize> = 7..=40;

/// What its keys do, for the help. They have no names in `config.toml`.
const KEYS: &[(&[&str], &str)] = &[
    (&["a label"], "Copy what it is on and leave"),
    (&["in capitals"], "Paste it and leave"),
    (&["Esc"], "Leave"),
];

pub(crate) fn help() -> Vec<HelpEntry> {
    unnamed_keys(KEYS)
}

/// Something on the screen that a label picks out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    label: String,
    text: String,
    /// The columns of it that are on the screen, in each of its lines. There is at least one.
    parts: Vec<(usize, Range<usize>)>,
}

impl Match {
    /// The keys that pick it, in lowercase.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// All of it, also what is off the screen.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where it starts to show, which is where its label goes.
    pub fn at(&self) -> Position {
        let (line, columns) = &self.parts[0];
        Position {
            line: *line,
            column: columns.start,
        }
    }

    /// The columns of it that are on the screen, in each of its lines.
    pub fn parts(&self) -> impl Iterator<Item = (usize, Range<usize>)> + '_ {
        self.parts.iter().cloned()
    }
}

/// Quick select over the lines that show.
#[derive(Clone, Debug)]
pub struct QuickSelect {
    /// The room it was started in.
    size: Size,
    /// The line at the top of the screen.
    top: usize,
    /// From the one nearest the cursor.
    matches: Vec<Match>,
    /// The keys of a label typed so far, in lowercase.
    typed: String,
    /// Whether one of them was a capital.
    pastes: bool,
}

impl QuickSelect {
    /// Quick select on a screen of this size, which starts at `start.top` of `source`.
    pub fn new(source: &dyn LineSource, size: Size, start: Start) -> Self {
        let Start { top, cursor } = start;
        let width = usize::from(size.width);
        let bottom = source.line_count().min(top + usize::from(size.height));
        // What wraps onto the screen begins above it.
        let mut index = top.min(bottom);
        while index > 0 && source.line(index - 1).wraps.is_some() {
            index -= 1;
        }
        let mut found = Vec::new();
        while index < bottom {
            let line = Unwrapped::new(source, index);
            for bytes in matches(&line.text) {
                let shows = |(at, columns): &(usize, Range<usize>)| {
                    (top..bottom).contains(at) && columns.start < width
                };
                let parts: Vec<_> = line.parts(&bytes).filter(shows).collect();
                if !parts.is_empty() {
                    found.push(Match {
                        label: String::new(),
                        text: line.text[bytes].to_owned(),
                        parts,
                    });
                }
            }
            index = line.next;
        }
        // Lines count before columns do. Equally near ones stay in the order they are in.
        found.sort_by_key(|it| {
            let at = it.at();
            (
                at.line.abs_diff(cursor.line),
                at.column.abs_diff(cursor.column),
            )
        });
        let labels = labels(found.len());
        for (found, label) in found.iter_mut().zip(labels) {
            found.label = label;
        }
        Self {
            size,
            top,
            matches: found,
            typed: String::new(),
            pastes: false,
        }
    }

    /// The room it was started in, which its matches are those of.
    pub(crate) fn size(&self) -> Size {
        self.size
    }

    /// The line at the top of the screen.
    pub fn top(&self) -> usize {
        self.top
    }

    /// What can be picked, from the one nearest the cursor.
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// The keys of a label typed so far, in lowercase.
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// Takes a key. A label's last one copies what it is on, or pastes it if one of its keys was
    /// a capital, and leaves. A key that no label goes on with does nothing.
    pub fn key(&mut self, key: KeyEvent) -> Vec<Outcome> {
        let key = canonical(key);
        let typed = match key.code {
            KeyCode::Esc => return vec![Outcome::Leave],
            KeyCode::Char(typed) if key.modifiers.is_empty() => typed,
            _ => return Vec::new(),
        };
        let mut label = self.typed.clone();
        label.push(typed.to_ascii_lowercase());
        if !self.matches.iter().any(|it| it.label.starts_with(&label)) {
            return Vec::new();
        }
        self.typed = label;
        self.pastes |= typed.is_ascii_uppercase();
        let Some(found) = self.matches.iter().find(|it| it.label == self.typed) else {
            return Vec::new();
        };
        let text = found.text.clone();
        let outcome = if self.pastes {
            Outcome::Paste(text)
        } else {
            Outcome::Copy(text)
        };
        vec![outcome, Outcome::Leave]
    }
}

/// The shortest labels for `count` matches of which none starts another, the short ones first.
fn labels(count: usize) -> Vec<String> {
    let mut labels: Vec<String> = HOME_ROW.iter().map(char::to_string).collect();
    while labels.len() < count {
        // The last of the shortest ones makes room for those that start with it.
        let shortest = labels[0].len();
        let last = labels.iter().rposition(|it| it.len() == shortest);
        let start = labels.remove(last.unwrap_or(0));
        labels.extend(HOME_ROW.iter().map(|key| format!("{start}{key}")));
    }
    labels.truncate(count);
    labels
}

/// Where `text` has web addresses, paths, references to a line of a file, git hashes and IP
/// addresses, in order. Of those that overlap, the first stands, or else the longest.
fn matches(text: &str) -> Vec<Range<usize>> {
    let mut found = addresses(text);
    found.extend(paths(text));
    found.extend(hashes(text));
    found.extend(ip_addresses(text));
    found.sort_by_key(|it| (it.start, usize::MAX - it.end));
    let mut end = 0;
    found.retain(|it| {
        let stands = it.start >= end;
        if stands {
            end = it.end;
        }
        stands
    });
    found
}

/// The stretches of `text` whose characters all belong.
fn runs(text: &str, belongs: impl Fn(char) -> bool) -> impl Iterator<Item = Range<usize>> {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, first) = chars.find(|(_, it)| belongs(*it))?;
        let mut end = start + first.len_utf8();
        while let Some((at, next)) = chars.next_if(|(_, it)| belongs(*it)) {
            end = at + next.len_utf8();
        }
        Some(start..end)
    })
}

/// Addresses with a scheme, such as `https://` or `ssh://`.
fn addresses(text: &str) -> Vec<Range<usize>> {
    let in_scheme = |it: char| it.is_ascii_alphanumeric() || "+.-".contains(it);
    let separators = text.match_indices("://");
    let found = separators.filter_map(|(separator, _)| {
        let before = &text[..separator];
        let from = before.trim_end_matches(in_scheme).len();
        // A scheme starts with a letter.
        let start = from + before[from..].find(|it: char| it.is_ascii_alphabetic())?;
        let address = &text[start..];
        // The frame of a box isn't part of it.
        let frame = address.find(|it| ('\u{2500}'..='\u{259f}').contains(&it));
        let address = &address[..frame.unwrap_or(address.len())];
        let scheme = separator + "://".len() - start;
        let length = address_length(address, scheme, true);
        (length > scheme).then(|| start..start + length)
    });
    found.collect()
}

/// The stretches of `text` that may be paths. A folder or a file whose name is all in brackets or
/// parentheses, as web frameworks have them for routes, goes with what is around it.
fn path_runs(text: &str) -> Vec<Range<usize>> {
    let in_path = |it: char| it.is_alphanumeric() || "_.-~@+$%/".contains(it);
    let parts: Vec<_> = runs(text, in_path).collect();
    let mut joined = Vec::new();
    let mut at = 0;
    while at < parts.len() {
        let mut run = parts[at].clone();
        at += 1;
        while let [name, rest, ..] = &parts[at..]
            && text[..run.end].ends_with('/')
            && matches!(
                (&text[run.end..name.start], &text[name.end..rest.start]),
                ("[", "]") | ("(", ")")
            )
            && !text[name.clone()].contains('/')
            && text[rest.clone()].starts_with(['/', '.'])
        {
            run.end = rest.end;
            at += 2;
        }
        joined.push(run);
    }
    joined
}

/// Paths, which have a slash, and references to a line of a file, such as `src/main.rs:12:5`.
fn paths(text: &str) -> Vec<Range<usize>> {
    let found = path_runs(text).into_iter().filter_map(|run| {
        let mut path = &text[run.clone()];
        loop {
            // A shell's prompt puts a `$` right after the directory.
            if let Some(shorter) = path.strip_suffix('$') {
                path = shorter;
                continue;
            }
            // A full stop ends a sentence, but `.` and `..` are names.
            match path.strip_suffix('.') {
                Some(shorter)
                    if !["", "."].contains(&shorter.rsplit('/').next().unwrap_or(shorter)) =>
                {
                    path = shorter;
                }
                _ => break,
            }
        }
        let end = run.start + path.len();
        // A line, and maybe a column, right after all of the run.
        let line = if end == run.end {
            numbers_length(&text[end..])
        } else {
            0
        };
        let has_letter = path.contains(char::is_alphabetic);
        let is_path = has_letter && path.contains('/');
        if line > 0 && (is_path || is_file_name(path)) {
            Some(run.start..end + line)
        } else {
            is_path.then_some(run.start..end)
        }
    });
    found.collect()
}

/// How much of the start of `text` is `:line` or `:line:column`.
fn numbers_length(text: &str) -> usize {
    let mut length = 0;
    for _ in 0..2 {
        let Some(number) = text[length..].strip_prefix(':') else {
            break;
        };
        let after = number.trim_start_matches(|it: char| it.is_ascii_digit());
        if after.len() == number.len() || after.starts_with(|it: char| it.is_alphanumeric()) {
            break;
        }
        length = text.len() - after.len();
    }
    length
}

/// Whether a name without a slash is a file's: it has an extension, or is like `Makefile`.
fn is_file_name(name: &str) -> bool {
    let has_extension = name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty() && extension.contains(|it: char| it.is_alphabetic())
    });
    has_extension || name.ends_with("file") && name.starts_with(|it: char| it.is_uppercase())
}

/// Words that are all hex characters, as many as a git hash has.
fn hashes(text: &str) -> Vec<Range<usize>> {
    let words = runs(text, |it| it.is_alphanumeric() || it == '_');
    let hashes = words.filter(|word| {
        let word = &text[word.clone()];
        HASH_LENGTH.contains(&word.len()) && word.bytes().all(|it| it.is_ascii_hexdigit())
    });
    hashes.collect()
}

/// IPv4 and IPv6 addresses, without a port or a zone.
fn ip_addresses(text: &str) -> Vec<Range<usize>> {
    // With all letters, so that a part of a word isn't taken for one.
    let v4 = runs(text, |it| it.is_alphanumeric() || "_.".contains(it)).filter_map(|run| {
        let word = &text[run.clone()];
        let start = run.start + word.len() - word.trim_start_matches('.').len();
        let address = word.trim_matches('.');
        address.parse::<Ipv4Addr>().ok()?;
        Some(start..start + address.len())
    });
    let v6 = runs(text, |it| it.is_alphanumeric() || "_.:".contains(it)).filter_map(|run| {
        let mut start = run.start;
        let mut address = text[run].trim_end_matches('.');
        // One colon on its own belongs to the text around it.
        if address.ends_with(':') && !address.ends_with("::") {
            address = &address[..address.len() - 1];
        }
        if address.starts_with(':') && !address.starts_with("::") {
            address = &address[1..];
            start += 1;
        }
        // What names it, as in `addr:fe80::1`, has characters that no address has.
        if let Some((name, rest)) = address.split_once(':')
            && !name.bytes().all(|it| it.is_ascii_hexdigit())
            && !rest.starts_with(':')
        {
            start += name.len() + 1;
            address = rest;
        }
        // `::` alone is an address too, but code is full of it, so it needs a digit.
        address
            .contains(|it: char| it.is_ascii_hexdigit())
            .then_some(())?;
        address.parse::<Ipv6Addr>().ok()?;
        Some(start..start + address.len())
    });
    v4.chain(v6).collect()
}
