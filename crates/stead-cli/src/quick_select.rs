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

/// How the names of hosts end more often than those of files do.
const HOST_ENDINGS: [&str; 9] = [
    "localhost",
    "local",
    "internal",
    "com",
    "net",
    "org",
    "io",
    "dev",
    "app",
];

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
    let files = files(text);
    let mut found = addresses(text);
    let references = files.iter().filter(|it| it.stands);
    found.extend(references.map(|it| it.start..it.end));
    found.extend(hashes(text));
    found.extend(ip_addresses(text, &files));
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
        let frame = address.find(is_frame);
        let address = &address[..frame.unwrap_or(address.len())];
        let address = &address[..address.find("](").unwrap_or(address.len())];
        let scheme = separator + "://".len() - start;
        let length = address_length(address, scheme, true);
        (length > scheme).then(|| start..start + length)
    });
    found.collect()
}

/// Whether this is what boxes and rails are drawn with.
fn is_frame(it: char) -> bool {
    ('\u{2500}'..='\u{259f}').contains(&it)
}

/// What a line has before `at`, inside the frame around that.
fn before_in_frame(text: &str, at: usize) -> &str {
    text[..at].rsplit(is_frame).next().unwrap_or_default()
}

/// Whether paths have this character.
fn in_path(it: char) -> bool {
    it.is_alphanumeric() || "_.-~@+$%/".contains(it)
}

/// The stretches of `text` that may be paths. A folder or a file whose name is all in brackets or
/// parentheses, as web frameworks have them for routes, goes with what is around it.
fn path_runs(text: &str) -> Vec<Range<usize>> {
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

/// Whether a `-` at `at` starts a command's argument. Otherwise it is the sign of a diff's line, as
/// in `-Library/x`, or can't be told from one.
fn is_argument(text: &str, at: usize) -> bool {
    let before = before_in_frame(text, at);
    if before.ends_with(|it| "\"'`=,([".contains(it)) {
        return true;
    }
    let lead = before.trim_end();
    if lead.is_empty() {
        // Next to a frame, or after one blank, a diff's sign can be there too.
        let is_framed = before.len() < at;
        return !is_framed && before.chars().count() > 1;
    }
    // A sign or a bullet before the blanks leaves no room for another sign.
    let follows = lead.contains(char::is_alphabetic) || lead.ends_with(['+', '-', '*', '•']);
    follows && lead.len() < before.len()
}

/// Where the path in this run starts: after the signs of a diff's line, or after a command's flag.
fn path_start(text: &str, run: &Range<usize>) -> usize {
    let path = &text[run.clone()];
    let is_argument = path.starts_with("+-") || is_argument(text, run.start);
    // A flag may start the line of a diff: `+-I/usr/include`. An argument with `--` has a long name.
    let flagged = path
        .strip_prefix("+-")
        .or_else(|| path.strip_prefix("--").filter(|_| !is_argument))
        .or_else(|| path.strip_prefix('-'));
    if let Some(flagged) = flagged {
        let is_rooted = |folder: &str| {
            let roots = ["/", "./", "../", "~/", "$"];
            folder.contains('/') && roots.iter().any(|root| folder.starts_with(root))
        };
        let known = SEARCH_FLAGS.iter().find_map(|flag| {
            let folder = flagged.strip_prefix(flag)?;
            let is_flag = flag.len() == 1 && folder.contains('/') && is_argument;
            (is_rooted(folder) || is_flag).then_some(folder)
        });
        // Any letter can be a flag, as in `tar -C/tmp`.
        let folder = known.or_else(|| {
            let folder = flagged.strip_prefix(|it: char| it.is_ascii_alphabetic())?;
            (is_argument && is_rooted(folder)).then_some(folder)
        });
        if let Some(folder) = folder {
            return run.end - folder.len();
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

/// Whether the digits at the start of this run are a port, as in `localhost:3000/api` or `53/udp`.
fn starts_with_port(text: &str, run: &Range<usize>) -> bool {
    let (first, rest) = text[run.clone()].split_once('/').unwrap_or_default();
    if first.is_empty() || !first.bytes().all(|it| it.is_ascii_digit()) {
        return false;
    }
    if ["tcp", "udp"].contains(&rest.trim_end_matches('.')) {
        return true;
    }
    let Some(before) = text[..run.start].strip_suffix(':') else {
        return false;
    };
    // An IPv6 address has brackets around it before a port.
    if let Some(bracketed) = before.strip_suffix(']') {
        let address = bracketed.rsplit('[').next().unwrap_or_default();
        return address.contains(':');
    }
    let in_host = |it: char| it.is_alphanumeric() || "_.-".contains(it);
    let host = &before[before.trim_end_matches(in_host).len()..];
    let ending = host.rsplit('.').next().unwrap_or_default();
    host == "localhost"
        || host.parse::<Ipv4Addr>().is_ok()
        // A name that starts with a full stop is a file's, such as `.env.local`.
        || host.find('.').is_some_and(|it| it > 0) && HOST_ENDINGS.contains(&ending)
}

/// Whether this has a slash and isn't only numbers, such as `24/7`.
fn is_path(text: &str) -> bool {
    text.contains('/') && text.contains(char::is_alphabetic)
}

/// The name of a file or a path to it, and the line after it if it has one.
struct File {
    start: usize,
    name_end: usize,
    /// After its line and column, which `src/main.rs:12:5` has.
    end: usize,
    /// Whether it can be picked. A name needs a slash or a line for that.
    stands: bool,
}

/// Paths, which have a slash, and names of files.
fn files(text: &str) -> Vec<File> {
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
        let name_end = run.start + path.len();
        // A line, and maybe a column, right after all of the run.
        let line = if name_end == run.end {
            numbers_length(&text[name_end..])
        } else {
            0
        };
        let is_path = is_path(path);
        (is_path || is_file_name(path)).then_some(File {
            start: run.start,
            name_end,
            end: name_end + line,
            stands: is_path || line > 0,
        })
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
    // An address is what the line says, and so is a time, such as `12:30:45`.
    let is_address = |it: &Range<usize>| starts_address_not_line(&text[it.start..]);
    if let Some(address) = numbers.iter().position(is_address) {
        numbers.truncate(address);
    }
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

/// Whether the number of `length` digits at the start of `text` only begins a word, an IPv4 address,
/// a fraction, a date, or the path or name of a file.
fn begins_something(text: &str, length: usize) -> bool {
    let is_digit = |it: char| it.is_ascii_digit();
    let after = &text[length..];
    let is_word = after.starts_with(char::is_alphanumeric);
    // As in `127.0.0.1`, `1/2` or `12/27/2026`.
    let goes_on = after
        .strip_prefix(['.', '/'])
        .is_some_and(|it| it.starts_with(is_digit));
    // As in `2026-12-27`.
    let is_date = after.strip_prefix('-').is_some_and(|month| {
        let day = month.trim_start_matches(is_digit);
        (1..=2).contains(&(month.len() - day.len()))
            && day
                .strip_prefix('-')
                .is_some_and(|it| it.starts_with(is_digit))
    });
    // As in `2024/plan.md`.
    let path = text.split(|it| !in_path(it)).next().unwrap_or_default();
    is_word || goes_on || is_date || is_path(path) || is_file_name(path)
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
/// `::`, with the four digits of a global, local or multicast one, or as those do that stand for an
/// IPv4 one.
fn starts_address(text: &str) -> bool {
    let of_group = |group: &str| {
        let group = group.to_ascii_lowercase();
        let starts = ["2", "3", "fc", "fd", "fe8", "fe9", "fea", "feb", "ff0"];
        group.len() == 4 && starts.iter().any(|start| group.starts_with(start))
    };
    text.starts_with("::")
        || text
            .get(..8)
            .is_some_and(|it| it.eq_ignore_ascii_case("64:ff9b:"))
        || text
            .split_once(':')
            .is_some_and(|(group, _)| of_group(group))
}

/// Whether IPv6 addresses, or the words around them, have this character. It is any letter, so that
/// a part of a word isn't taken for an address.
fn in_ipv6_run(it: char) -> bool {
    it.is_alphanumeric() || "_.:".contains(it)
}

/// The IPv6 address that `text` starts with, if it isn't a part of a word or a name in code, such as
/// `A::A()`.
fn leading_address(text: &str) -> Option<&str> {
    let (run, after) = text.split_at(text.find(|it| !in_ipv6_run(it)).unwrap_or(text.len()));
    let address = without_punctuation(run);
    address.parse::<Ipv6Addr>().ok()?;
    let has_digit = address.contains(|it: char| it.is_ascii_digit());
    // `::` alone is an address too, but code is full of it.
    let is_plain = address != "::" && !address.contains(|it: char| it.is_ascii_uppercase());
    let is_address = has_digit || starts_address(address) && is_plain;
    (is_address && !after.starts_with('(')).then_some(address)
}

/// The same where a line number may come first. Then `12:A::A` and `12::` aren't addresses but a line
/// and the start of what it says.
fn address_not_line(text: &str) -> Option<&str> {
    let address = leading_address(text)?;
    let said = address.trim_start_matches(|it: char| it.is_ascii_digit());
    let has_number = said.len() < address.len() && said.starts_with(':');
    if !has_number || said.contains(|it: char| it.is_ascii_digit()) {
        return Some(address);
    }
    let is_address = if said.contains(char::is_alphabetic) {
        starts_address(address) && !said.contains(char::is_uppercase)
    } else {
        // As in `2000::/3`.
        text[address.len()..].starts_with('/')
    };
    is_address.then_some(address)
}

/// Whether `text` starts with an IPv6 address that can be told from a line number and what it says.
fn starts_address_not_line(text: &str) -> bool {
    address_not_line(text).is_some_and(starts_address)
}

/// What is after a line number, and maybe a column, at the start of `text` if that is an IPv6
/// address. All of it can look like one address: `3:fe80::1`.
fn after_line_numbers(text: &str) -> Option<&str> {
    if starts_address_not_line(text) {
        return None;
    }
    let mut rest = text;
    for _ in 0..2 {
        let (number, after) = rest.split_once(':')?;
        if number.is_empty() || !number.bytes().all(|it| it.is_ascii_digit()) {
            return None;
        }
        rest = after;
        if starts_address_not_line(rest) {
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

/// IPv4 and IPv6 addresses, without a port or a zone. `files` are those in `text`.
fn ip_addresses(text: &str, files: &[File]) -> Vec<Range<usize>> {
    // With all letters, so that a part of a word isn't taken for one.
    let v4 = runs(text, |it| it.is_alphanumeric() || "_.".contains(it)).filter_map(|run| {
        let word = &text[run.clone()];
        let start = run.start + word.len() - word.trim_start_matches('.').len();
        let address = word.trim_matches('.');
        address.parse::<Ipv4Addr>().ok()?;
        Some(start..start + address.len())
    });
    let v6 = runs(text, in_ipv6_run).filter_map(|run| {
        // After a file and its line, as `grep` prints them.
        let file = files
            .iter()
            .rfind(|file| run.contains(&file.name_end) && text[file.end..run.end].starts_with(':'));
        let mut rest = &text[file.map_or(run.start, |file| file.end + 1)..];
        // One colon on its own belongs to the text around it.
        if file.is_none() && rest.starts_with(':') && !rest.starts_with("::") {
            rest = &rest[1..];
        }
        // A name comes first where it has characters that no address has, as in `addr:fe80::1`.
        let name = rest.split_once(':').filter(|(name, after)| {
            name.contains(|it: char| !it.is_ascii_hexdigit())
                && name.chars().all(in_ipv6_run)
                && (!after.starts_with(':') || after.starts_with("::"))
        });
        if let Some((_, after)) = name {
            rest = after;
        }
        let starts_line = !before_in_frame(text, run.start).contains(char::is_alphanumeric);
        // Where `grep` puts a line number.
        if file.is_none() && (name.is_some() || starts_line) {
            rest = after_line_numbers(rest).unwrap_or(rest);
        }
        let address = if file.is_some() || name.is_some() || starts_line {
            address_not_line(rest)?
        } else {
            leading_address(rest)?
        };
        let start = text.len() - rest.len();
        Some(start..start + address.len())
    });
    v4.chain(v6).collect()
}
