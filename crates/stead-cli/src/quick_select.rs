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

/// The flags of compilers that take a folder to look in without a blank before it.
const SEARCH_FLAGS: [&str; 6] = ["I", "L", "F", "B", "isystem", "iquote"];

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

    /// How many lines, and then columns, what shows of it is away from `cursor`.
    fn distance(&self, cursor: Position) -> (usize, usize) {
        let distances = self.parts.iter().map(|(line, columns)| {
            let column = if columns.contains(&cursor.column) {
                0
            } else {
                let start = cursor.column.abs_diff(columns.start);
                start.min(cursor.column.abs_diff(columns.end - 1))
            };
            (line.abs_diff(cursor.line), column)
        });
        distances.min().unwrap_or_default()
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
        found.sort_by_key(|it| it.distance(cursor));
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
        // The frame of a box isn't part of it, nor where a markdown link leads after its text.
        let frame = address.find(|it| ('\u{2500}'..='\u{259f}').contains(&it));
        let address = &address[..frame.unwrap_or(address.len())];
        let address = &address[..address.find("](").unwrap_or(address.len())];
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

/// Whether only blanks come before `at`.
fn starts_the_line(text: &str, at: usize) -> bool {
    text[..at].trim().is_empty()
}

/// Where the path in this run starts: after the signs of a diff's line, or after a compiler's flag.
fn path_start(text: &str, run: &Range<usize>) -> usize {
    let path = &text[run.clone()];
    if let Some(flagged) = path.strip_prefix('-') {
        for flag in SEARCH_FLAGS {
            let Some(folder) = flagged.strip_prefix(flag) else {
                continue;
            };
            let is_rooted = ["/", "./", "../", "~/", "$"]
                .iter()
                .any(|root| folder.starts_with(root));
            // Before a name, a `-` at the start of a line is a diff's: `-Library/x`.
            let is_flag =
                flag.len() == 1 && folder.contains('/') && !starts_the_line(text, run.start);
            if is_rooted || is_flag {
                return run.end - folder.len();
            }
        }
    }
    let unsigned = path.trim_start_matches(['+', '-']);
    // Without a slash it is a name, such as SvelteKit's `+page.svelte`.
    if unsigned.contains('/') {
        run.end - unsigned.len()
    } else {
        run.start
    }
}

/// Whether the digits at the start of this run are a port, as in `localhost:3000/api`.
fn starts_with_port(text: &str, run: &Range<usize>) -> bool {
    let host = text[..run.start].strip_suffix(':');
    let first = text[run.clone()].split('/').next().unwrap_or_default();
    host.is_some_and(|it| it.ends_with(|it: char| it.is_alphanumeric() || it == ']'))
        && !first.is_empty()
        && first.bytes().all(|it| it.is_ascii_digit())
}

/// Paths, which have a slash, and references to a line of a file, such as `src/main.rs:12:5`.
fn paths(text: &str) -> Vec<Range<usize>> {
    let runs = path_runs(text).into_iter();
    let runs = runs.filter(|run| !starts_with_port(text, run));
    let found = runs.filter_map(|run| {
        let run = path_start(text, &run)..run.end;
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

/// How much of the start of `text` is `:line` or `:line:column`. What a line says may start with
/// digits too, after the colon that `grep` puts before it.
fn numbers_length(text: &str) -> usize {
    // The digits after each of the colons.
    let mut numbers: Vec<Range<usize>> = Vec::new();
    let mut at = 0;
    while let Some(number) = text[at..].strip_prefix(':') {
        let rest = number.trim_start_matches(|it: char| it.is_ascii_digit());
        if rest.len() == number.len() {
            break;
        }
        numbers.push(at + 1..text.len() - rest.len());
        at = text.len() - rest.len();
    }
    // A time, such as `12:30:45`, is what the line says.
    let is_time = |three: &[Range<usize>]| three.iter().all(|it| it.len() == 2);
    if let Some(time) = numbers.windows(3).rposition(is_time) {
        numbers.truncate(time);
    }
    // After more than a line and a column, the second one is what the line says.
    let most = if numbers.len() > 2 { 1 } else { 2 };
    let numbers = numbers.iter().take(most);
    let of_file = numbers.take_while(|it| !begins_something(&text[it.start..], it.len()));
    of_file.last().map_or(0, |it| it.end)
}

/// Whether the number of `length` digits at the start of `text` only begins a word, a date or an
/// address.
fn begins_something(text: &str, length: usize) -> bool {
    let is_digit = |it: char| it.is_ascii_digit();
    let after = &text[length..];
    let is_word = after.starts_with(char::is_alphanumeric);
    // As in `127.0.0.1`.
    let is_dotted = after
        .strip_prefix('.')
        .is_some_and(|it| it.starts_with(is_digit));
    // As in `2026-12-27` or `12/27/2026`.
    let is_date = ['-', '/'].into_iter().any(|separator| {
        after.strip_prefix(separator).is_some_and(|month| {
            let day = month.trim_start_matches(is_digit);
            (1..=2).contains(&(month.len() - day.len()))
                && day
                    .strip_prefix(separator)
                    .is_some_and(|it| it.starts_with(is_digit))
        })
    });
    let in_address = |it: char| it.is_ascii_hexdigit() || ".:".contains(it);
    let address = text.split(|it| !in_address(it)).next().unwrap_or_default();
    let address = without_punctuation(address);
    let is_ipv6 = address.parse::<Ipv6Addr>().is_ok() && after_line_numbers(address).is_none();
    is_word || is_dotted || is_date || is_ipv6
}

/// An IPv6 address without the full stop or the one colon that the text around it has after it.
fn without_punctuation(address: &str) -> &str {
    let address = address.trim_end_matches('.');
    if address.ends_with(':') && !address.ends_with("::") {
        &address[..address.len() - 1]
    } else {
        address
    }
}

/// Whether `text` starts as an IPv6 address does that can be told from a number before it: with
/// `::`, or with the four digits of a global, local or multicast one.
fn starts_address(text: &str) -> bool {
    let of_group = |group: &str| {
        let group = group.to_ascii_lowercase();
        let starts = ["2", "3", "fc", "fd", "fe8", "fe9", "fea", "feb", "ff0"];
        group.len() == 4 && starts.iter().any(|start| group.starts_with(start))
    };
    text.starts_with("::")
        || text
            .split_once(':')
            .is_some_and(|(group, _)| of_group(group))
}

/// The IPv6 address after a line number, and maybe a column, at the start of `text`, which as a
/// whole can look like one address: `3:fe80::1`.
fn after_line_numbers(text: &str) -> Option<&str> {
    let mut rest = text;
    for _ in 0..2 {
        let (number, after) = rest.split_once(':')?;
        if number.is_empty() || !number.bytes().all(|it| it.is_ascii_digit()) {
            return None;
        }
        rest = after;
        if starts_address(rest) && rest.parse::<Ipv6Addr>().is_ok() {
            return Some(rest);
        }
    }
    None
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
        let mut address = without_punctuation(&text[run]);
        // One colon on its own belongs to the text around it.
        if address.starts_with(':') && !address.starts_with("::") {
            address = &address[1..];
            start += 1;
        }
        // A name comes first where it has characters that no address has, as in `addr:fe80::1`, or
        // where it ends a path, as in `/tmp/cafe:3:fe80::1`.
        let is_file = text[..start].ends_with('/');
        let name = address.split_once(':').filter(|(name, rest)| {
            let is_hex = name.bytes().all(|it| it.is_ascii_hexdigit());
            !rest.starts_with(':') && (!is_hex || is_file && after_line_numbers(rest).is_some())
        });
        if let Some((name, rest)) = name {
            start += name.len() + 1;
            address = rest;
        }
        // Where `grep` puts a line number.
        if (name.is_some() || starts_the_line(text, start))
            && let Some(rest) = after_line_numbers(address)
        {
            start += address.len() - rest.len();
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
