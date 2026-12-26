//! The colours of the outer terminal, the one `stead` runs in. Steady answers the programs in its
//! Terminals with them.
//!
//! [`OuterPalette`] asks for them and puts the answers together. The answers arrive among the
//! user's keys, where crossterm can't read them: it takes a colour for typed text, and waits
//! without end for the rest of what it doesn't know. So a [`Filter`] takes them out first. It also
//! puts the two keys that crossterm would wait on in a form that it can read.

use std::time::{Duration, Instant};

use stead_protocol::terminal::{TerminalColourScheme, TerminalPalette, TerminalRgb};

/// How many colours are asked for by index: the ANSI ones.
const ANSI: usize = 16;

/// How long the outer terminal has to answer. Nothing waits for it meanwhile.
const PATIENCE: Duration = Duration::from_secs(1);

/// How long an answer to a question that was given up may still come. Later than that, it is a
/// change of the scheme after all.
const LATE: Duration = Duration::from_secs(10);

/// The longest answer there is, by far.
const LONGEST: usize = 256;

/// Something the outer terminal said about its colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// The default colour of text (`OSC 10`).
    Foreground(TerminalRgb),
    /// The default colour behind it (`OSC 11`).
    Background(TerminalRgb),
    /// An entry of its palette (`OSC 4`).
    Colour(u8, TerminalRgb),
    /// Its scheme. It says this when asked (`CSI ? 996 n`), and when it changes (mode 2031).
    Scheme(TerminalColourScheme),
}

/// Takes what the outer terminal reports out of the input.
#[derive(Debug, Default)]
pub struct Filter {
    /// The start of what may become a report.
    held: Vec<u8>,
    /// Whether a report came last. They come one after another, so an Escape after one is likely
    /// the start of the next.
    after_report: bool,
}

/// What the input starts with.
enum Start {
    /// This many bytes for crossterm.
    Input(usize),
    /// This many bytes from the terminal itself, and what they report, if that is known.
    Report(usize, Option<Report>),
    /// What may become a report.
    Unfinished,
}

impl Filter {
    /// Takes the reports out of `bytes`, and returns the rest.
    pub fn split(&mut self, bytes: &[u8], reports: &mut Vec<Report>) -> Vec<u8> {
        let mut all = std::mem::take(&mut self.held);
        all.extend_from_slice(bytes);
        let mut input = Vec::with_capacity(all.len());
        let mut rest = &all[..];
        while !rest.is_empty() {
            let next = match rest {
                b"\x1b" if self.after_report => Start::Unfinished,
                rest => start(rest),
            };
            let taken = match next {
                Start::Input(length) => {
                    self.after_report = false;
                    input.extend_from_slice(&rest[..length]);
                    length
                }
                Start::Report(length, report) => {
                    self.after_report = true;
                    reports.extend(report);
                    length
                }
                Start::Unfinished => {
                    self.held = rest.to_vec();
                    break;
                }
            };
            rest = &rest[taken..];
        }
        input
    }

    /// How long to wait for more input before [`give_up`](Self::give_up), if anything is held.
    pub fn patience(&self) -> Option<Duration> {
        match self.held.len() {
            0 => None,
            // It may be a key, which should act soon.
            1..=2 => Some(Duration::from_millis(50)),
            _ => Some(PATIENCE),
        }
    }

    /// Returns what was held, if it is the user's after all: `Esc`, `A-]`, `A-[` or `A-O`. A
    /// terminal with enhanced keys reports those chords in another form, so from one it is the
    /// start of a sequence whose rest is late.
    pub fn give_up(&mut self, has_enhanced_keys: bool) -> Vec<u8> {
        self.after_report = false;
        let held = std::mem::take(&mut self.held);
        match &held[..] {
            // To crossterm these start a sequence, which the next key would become a part of.
            b"\x1b[" if !has_enhanced_keys => b"\x1b[91;3u".to_vec(),
            b"\x1bO" if !has_enhanced_keys => b"\x1b[79;4u".to_vec(),
            [_, _, _, ..] => Vec::new(),
            _ => held,
        }
    }
}

/// Looks at the start of `input`, which isn't empty.
fn start(input: &[u8]) -> Start {
    match input {
        b"\x1b[" | b"\x1b]" | b"\x1bO" => Start::Unfinished,
        [b'\x1b', b'[', b'?', rest @ ..] => {
            let is_parameter = |byte: &u8| (b' '..=b'?').contains(byte);
            let length = rest.iter().take_while(|byte| is_parameter(byte)).count();
            let whole = 3 + length + 1;
            match rest.get(length) {
                None if input.len() < LONGEST => Start::Unfinished,
                None => Start::Report(input.len(), None),
                // What crossterm asks for itself.
                Some(b'u' | b'c') => Start::Input(whole),
                Some(b'n') => Start::Report(whole, scheme(&rest[..length])),
                Some(b'@'..=b'~') => Start::Report(whole, None),
                Some(_) => Start::Report(whole - 1, None),
            }
        }
        [b'\x1b', b']', b'0'..=b'9', ..] => {
            let rest = &input[2..];
            let end = rest.iter().position(|byte| byte.is_ascii_control());
            let text = &rest[..end.unwrap_or(rest.len())];
            let length = 2 + text.len();
            match &rest[text.len()..] {
                [b'\x07', ..] => Start::Report(length + 1, colour(text)),
                [b'\x1b', b'\\', ..] => Start::Report(length + 2, colour(text)),
                [] | [b'\x1b'] if input.len() < LONGEST => Start::Unfinished,
                _ => Start::Input(1),
            }
        }
        _ => Start::Input(1),
    }
}

/// What the parameters of a `CSI ? … n` say of the scheme.
fn scheme(parameters: &[u8]) -> Option<Report> {
    match parameters {
        b"997;1" => Some(Report::Scheme(TerminalColourScheme::Dark)),
        b"997;2" => Some(Report::Scheme(TerminalColourScheme::Light)),
        _ => None,
    }
}

/// What the text of an OSC says of a colour, such as `4;1;rgb:ffff/0000/0000`.
fn colour(text: &[u8]) -> Option<Report> {
    let text = str::from_utf8(text).ok()?;
    let (code, rest) = text.split_once(';')?;
    match code {
        "10" => Some(Report::Foreground(rgb(rest)?)),
        "11" => Some(Report::Background(rgb(rest)?)),
        "4" => {
            let (index, colour) = rest.split_once(';')?;
            Some(Report::Colour(index.parse().ok()?, rgb(colour)?))
        }
        _ => None,
    }
}

/// A colour as X11 writes it: `rgb:` or `rgba:`, and one to four hexadecimal digits for each part.
fn rgb(text: &str) -> Option<TerminalRgb> {
    let (kind, parts) = text.split_once(':')?;
    if !matches!(kind, "rgb" | "rgba") {
        return None;
    }
    let mut parts = parts.split('/').map(|part| {
        let value = u32::from_str_radix(part, 16).ok()?;
        let most = match part.len() {
            digits @ 1..=4 => (1 << (4 * digits)) - 1,
            _ => return None,
        };
        u8::try_from((value * 255 + most / 2) / most).ok()
    });
    Some(TerminalRgb {
        r: parts.next()??,
        g: parts.next()??,
        b: parts.next()??,
    })
}

/// Asks the outer terminal for its colours, at the start and when its scheme changes.
#[derive(Debug, Default)]
pub struct OuterPalette {
    probe: Option<Probe>,
    /// Until when the scheme that was asked for may still arrive, though the time for it is up.
    late_until: Option<Instant>,
}

/// The answers so far.
#[derive(Debug)]
struct Probe {
    until: Instant,
    /// How many times everything was asked for, less those that were answered to the end.
    unanswered: usize,
    foreground: Option<TerminalRgb>,
    background: Option<TerminalRgb>,
    ansi: [Option<TerminalRgb>; ANSI],
    scheme: Option<TerminalColourScheme>,
}

impl OuterPalette {
    /// Starts asking, and returns what to write to the outer terminal for it.
    pub fn ask(&mut self, now: Instant) -> String {
        let before = self.probe.take().map_or(0, |probe| probe.unanswered);
        self.probe = Some(Probe {
            until: now + PATIENCE,
            unanswered: before + 1,
            foreground: None,
            background: None,
            ansi: [None; ANSI],
            scheme: None,
        });
        // A terminal answers in this order, so the last answer is that to the last question.
        let mut query = "\x1b[?996n\x1b]10;?\x1b\\\x1b]11;?\x1b\\".to_owned();
        for index in 0..ANSI {
            query.push_str(&format!("\x1b]4;{index};?\x1b\\"));
        }
        query
    }

    /// Takes a report. Returns whether to [`ask`](Self::ask) anew, since the scheme has changed.
    #[must_use]
    pub fn report(&mut self, report: Report, now: Instant) -> bool {
        let Some(probe) = &mut self.probe else {
            let is_scheme = matches!(report, Report::Scheme(_));
            return is_scheme && self.late_until.take().is_none_or(|until| now >= until);
        };
        match report {
            Report::Foreground(colour) => probe.foreground = Some(colour),
            Report::Background(colour) => probe.background = Some(colour),
            Report::Colour(index, colour) => {
                let index = usize::from(index);
                if let Some(entry) = probe.ansi.get_mut(index) {
                    *entry = Some(colour);
                }
                if index == ANSI - 1 {
                    probe.unanswered = probe.unanswered.saturating_sub(1);
                }
            }
            // The question has one answer. Any other is a change.
            Report::Scheme(_) if probe.scheme.is_some() => return true,
            Report::Scheme(scheme) => probe.scheme = Some(scheme),
        }
        false
    }

    /// The colours, once every answer is in or the time for them is up. There are none if the
    /// outer terminal doesn't tell its default ones.
    pub fn poll(&mut self, now: Instant) -> Option<TerminalPalette> {
        let is_done = |probe: &mut Probe| probe.unanswered == 0 || now >= probe.until;
        let probe = self.probe.take_if(is_done)?;
        self.late_until = probe.scheme.is_none().then(|| now + LATE);
        let (foreground, background) = (probe.foreground?, probe.background?);
        let ansi = if probe.ansi.iter().all(Option::is_none) {
            Vec::new()
        } else {
            let defaults = stead_vt::Palette::default().colours;
            let defaults = defaults.map(|colour| TerminalRgb {
                r: colour.r,
                g: colour.g,
                b: colour.b,
            });
            let told = probe.ansi.into_iter().zip(defaults);
            told.map(|(told, default)| told.unwrap_or(default))
                .collect()
        };
        let scheme = probe.scheme.unwrap_or_else(|| {
            if brightness(background) > brightness(foreground) {
                TerminalColourScheme::Light
            } else {
                TerminalColourScheme::Dark
            }
        });
        Some(TerminalPalette {
            foreground,
            background,
            cursor: None,
            ansi,
            scheme,
        })
    }
}

/// How bright a colour looks.
fn brightness(TerminalRgb { r, g, b }: TerminalRgb) -> u32 {
    299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)
}
