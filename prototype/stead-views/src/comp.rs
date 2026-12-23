//! PROTOTYPE composer (soodoh/stead#444): the text model. Text is a list of cells, where a
//! chip is one cell, so motions, Backspace and wrapping treat it as one character.
//! Keys are in `compkeys.rs`, drawing in `compui.rs`.

use crate::data::history;
use ratatui::layout::Rect;
use ratatui::text::Span;
use std::cell::Cell as StdCell;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Command,
    Skill,
    File,
    Image,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Cell {
    Ch(char),
    /// Kind and the real text it stands for, which is what gets sent.
    Chip(Kind, String),
}

pub type Cells = Vec<Cell>;

impl Cell {
    pub fn is_space(&self) -> bool {
        matches!(self, Cell::Ch(c) if c.is_whitespace())
    }
    pub fn is_nl(&self) -> bool {
        matches!(self, Cell::Ch('\n'))
    }
}

/// F2, F3, F4, F6, F7, F9: what is being compared.
#[derive(Clone, Copy, Default)]
pub struct Variants {
    pub pop: usize,
    pub strip: usize,
    pub chip: usize,
    pub scene: usize,
    pub size: usize,
    pub harness: usize,
}

pub const POPS: [&str; 3] = ["A table", "B compact+detail", "C grouped"];
pub const STRIPS: [&str; 3] = ["A rows", "B bubbles", "C one line"];
pub const CHIPS: [&str; 3] = ["pill", "icon", "plain"];
pub const SCENES: [&str; 6] = ["suggestion", "pending", "question", "usage limit", "long Markdown", "empty"];
pub const SIZES: [(u16, u16); 4] = [(0, 0), (120, 40), (80, 24), (60, 20)];

pub struct Caps {
    pub name: &'static str,
    pub steer: bool,
    pub withdraw: bool,
    pub says_read: bool,
}
pub const HARNESSES: [Caps; 4] = [
    Caps { name: "Claude", steer: true, withdraw: true, says_read: true },
    Caps { name: "pi", steer: true, withdraw: true, says_read: true },
    Caps { name: "agy", steer: true, withdraw: false, says_read: false },
    Caps { name: "ACP agent", steer: false, withdraw: false, says_read: false },
];

pub struct Entry {
    pub kind: Kind,
    pub name: &'static str,
    pub desc: &'static str,
    pub src: &'static str,
}
const fn e(kind: Kind, name: &'static str, desc: &'static str, src: &'static str) -> Entry {
    Entry { kind, name, desc, src }
}
use Kind::{Command as C, File as F, Skill as S};
pub const ENTRIES: &[Entry] = &[
    e(C, "model", "Change the model for this Thread", "Stead"),
    e(C, "clear", "Start a Fresh session; earlier messages stay visible", "Stead"),
    e(C, "fork", "Fork this Thread from the last completed reply", "Stead"),
    e(C, "compact", "Summarise the conversation to free up context", "harness"),
    e(C, "goal", "Keep working across Turns until a condition is met", "harness"),
    e(C, "review", "Review a pull request", "harness"),
    e(C, "security-review", "Review the pending changes for security problems", "harness"),
    e(C, "init", "Write a CLAUDE.md for this repository", "harness"),
    e(C, "context", "Show what is using the context window", "harness"),
    e(S, "tdd", "Test-driven development. Use when the user wants to build features or fix bugs test-first, mentions \"red-green-refactor\", or wants integration tests.", "user"),
    e(S, "code-review", "Review the changes since a fixed point along two axes: Standards and Spec. Runs both reviews in parallel sub-agents and reports them side by side.", "user"),
    e(S, "codebase-design", "Shared vocabulary for designing deep modules. Use when designing or improving a module's interface.", "user"),
    e(S, "diagnosing-bugs", "Diagnosis loop for hard bugs and performance regressions.", "user"),
    e(S, "domain-modeling", "Build and sharpen a project's domain model.", "project"),
    e(S, "grilling", "Grill the user relentlessly about a plan, decision, or idea.", "project"),
    e(S, "prototype", "Build a throwaway prototype to answer a design question.", "project"),
    e(S, "research", "Investigate a question against high-trust primary sources and capture the findings as a Markdown file in the repo.", "user"),
    e(S, "pr", "Use when writing a PR body.", "user"),
    e(S, "simplify", "Review the changed code for reuse, simplification and efficiency, then apply the fixes.", "built in"),
    e(S, "wayfinder", "Chart a loose idea as a shared map of decision tickets, then work them one at a time.", "user"),
    e(S, "writing-for-agents", "Writing documents for agents.", "user"),
    e(F, "Cargo.toml", "", ""),
    e(F, "GLOSSARY.md", "", ""),
    e(F, "docs/roadmap.md", "", ""),
    e(F, "docs/adr/0006-the-thread-log-is-the-system-of-record.md", "", ""),
    e(F, "docs/adr/0015-stead-is-built-on-ratatui-and-crossterm.md", "", ""),
    e(F, "crates/stead-cli/src/app.rs", "", ""),
    e(F, "crates/stead-cli/src/composer.rs", "", ""),
    e(F, "crates/stead-cli/src/render.rs", "", ""),
    e(F, "crates/stead-cli/src/render/conversation.rs", "", ""),
    e(F, "crates/stead-cli/tests/common/fake_steady.rs", "", ""),
    e(F, "crates/stead-daemon/src/threads.rs", "", ""),
    e(F, "crates/stead-daemon/src/database/threads.rs", "", ""),
    e(F, "crates/stead-daemon/src/harnesses/launch.rs", "", ""),
    e(F, "crates/stead-harness/src/lib.rs", "", ""),
];
pub const MODELS: &[Entry] = &[
    e(C, "opus-5.5", "1M context", "claude-opus"),
    e(C, "sonnet-5.5", "1M context", "claude-sonnet"),
    e(C, "haiku-5.5", "200k context", "claude-sonnet"),
];

#[derive(Clone, Copy, PartialEq)]
pub enum PState {
    Queued,
    Sent,
}

#[derive(Clone)]
pub struct Pend {
    pub cells: Cells,
    pub state: PState,
}

pub struct Edit {
    pub at: usize,
    pub draft: Cells,
}

/// Where the text was last drawn, so a click can place the cursor.
#[derive(Clone, Copy, Default)]
pub struct Geom {
    pub text: Rect,
    pub first: usize,
}

#[derive(Default)]
pub struct Comp {
    pub cells: Cells,
    pub cur: usize,
    pub undo: Vec<(Cells, usize)>,
    pub redo: Vec<(Cells, usize)>,
    pub yank: Cells,
    pub op: Option<char>,
    pub hist: Option<usize>,
    pub hist_draft: Cells,
    pub sel: usize,
    /// The token whose popover Esc closed.
    pub closed: Option<usize>,
    pub pend: Vec<Pend>,
    pub edit: Option<Edit>,
    /// The pending message selected in the strip.
    pub psel: Option<usize>,
    pub log: Vec<Cells>,
    pub working: bool,
    pub question: bool,
    pub limited: bool,
    pub suggestion: Option<&'static str>,
    pub images: usize,
    pub geom: StdCell<Geom>,
    pub width: StdCell<u16>,
}

pub struct Pop {
    pub start: usize,
    pub end: usize,
    pub items: Vec<(&'static Entry, Vec<usize>)>,
    pub title: &'static str,
}

pub struct Row {
    pub start: usize,
    pub end: usize,
    pub indent: usize,
    /// Ends at a newline or the end of the text, so the cursor can be after its last cell.
    pub hard: bool,
}

pub fn text_of(cells: &[Cell]) -> String {
    let mut s = String::new();
    for c in cells {
        match c {
            Cell::Ch(c) => s.push(*c),
            Cell::Chip(_, raw) => s.push_str(raw),
        }
    }
    s
}

/// One character per cell, chips as U+FFFC, for code that looks at characters.
pub fn flat(cells: &[Cell]) -> Vec<char> {
    cells.iter().map(|c| if let Cell::Ch(c) = c { *c } else { '\u{fffc}' }).collect()
}

/// The chip a finished token stands for, if it names something known.
pub fn chip_for(tok: &str, at_start: bool) -> Option<Cell> {
    let name = tok.get(1..)?;
    let find = |k: Kind| ENTRIES.iter().any(|e| e.kind == k && e.name == name);
    match tok.chars().next()? {
        '/' if at_start && find(Kind::Command) => Some(Cell::Chip(Kind::Command, tok.into())),
        '/' if find(Kind::Skill) => Some(Cell::Chip(Kind::Skill, format!("${name}"))),
        '$' if find(Kind::Skill) => Some(Cell::Chip(Kind::Skill, tok.into())),
        '@' if find(Kind::File) => Some(Cell::Chip(Kind::File, tok.into())),
        _ => None,
    }
}

/// Text to cells, with known names as chips except in code.
pub fn parse(s: &str) -> Cells {
    let mut out: Cells = vec![];
    let mut code = false;
    let mut fence = false;
    let lines: Vec<&str> = s.split('\n').collect();
    for (li, line) in lines.iter().enumerate() {
        if li > 0 {
            out.push(Cell::Ch('\n'));
        }
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        for (wi, w) in line.split(' ').enumerate() {
            if wi > 0 {
                out.push(Cell::Ch(' '));
            }
            let chip = if code || fence { None } else { chip_for(w, out.is_empty()) };
            match chip {
                Some(c) => out.push(c),
                None => {
                    code ^= w.matches('`').count() % 2 == 1;
                    out.extend(w.chars().map(Cell::Ch));
                }
            }
        }
        code = false;
    }
    out
}

pub fn chip_label(kind: Kind, raw: &str, style: usize) -> String {
    let icon = match kind {
        Kind::Command => "\u{f120}",
        Kind::Skill => "\u{f0eb}",
        Kind::File => "\u{f15b}",
        Kind::Image => "\u{f03e}",
    };
    let name = match kind {
        Kind::File => raw.rsplit('/').next().unwrap_or(raw).trim_start_matches('@'),
        Kind::Image => raw.trim_matches(['[', ']']),
        _ => &raw[1..],
    };
    match style {
        0 => format!(" {icon} {name} "),
        1 => format!("{icon} {name}"),
        _ => raw.into(),
    }
}

pub fn cell_text(c: &Cell, style: usize, max: usize) -> String {
    match c {
        Cell::Ch('\t') => "    ".into(),
        Cell::Ch(c) => c.to_string(),
        Cell::Chip(k, raw) => {
            let l = chip_label(*k, raw, style);
            if l.chars().count() > max { l.chars().take(max.saturating_sub(1)).chain(['…']).collect() } else { l }
        }
    }
}

pub fn marker(line: &str) -> Option<regex::Captures<'_>> {
    thread_local!(static RE: regex::Regex = regex::Regex::new(r"^(\s*)(?:([-*+]) (\[[ xX]\] )?|(\d+)([.)]) |(> ?))").unwrap());
    RE.with(|r| r.captures(line))
}

/// Rows at most `width` wide. Words stay whole, chips never split, and list text hangs.
pub fn rows(cells: &[Cell], width: usize, style: usize) -> Vec<Row> {
    let width = width.max(4);
    let ch = flat(cells);
    let mut out = vec![];
    let mut ls = 0;
    let mut fence = false;
    loop {
        let le = (ls..ch.len()).find(|i| ch[*i] == '\n').unwrap_or(ch.len());
        let line: String = ch[ls..le].iter().collect();
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        let hang = if fence { 0 } else { marker(&line).map_or(0, |m| m[0].chars().count()).min(width / 3) };
        let mut i = ls;
        let mut indent = 0;
        loop {
            let avail = width - indent;
            let (mut w, mut j, mut brk) = (0, i, None);
            while j < le {
                let cw = Span::raw(cell_text(&cells[j], style, avail)).width();
                if w + cw > avail {
                    break;
                }
                if j > i && matches!(cells[j], Cell::Chip(..)) {
                    brk = Some(j);
                }
                w += cw;
                j += 1;
                if ch[j - 1] == ' ' || matches!(cells[j - 1], Cell::Chip(..)) {
                    brk = Some(j);
                }
            }
            if j < le {
                j = if ch[j] == ' ' || matches!(cells[j], Cell::Chip(..)) { j + usize::from(ch[j] == ' ') } else { brk.unwrap_or(j) }.max(i + 1);
            }
            out.push(Row { start: i, end: j, indent, hard: j >= le });
            if j >= le {
                break;
            }
            i = j;
            indent = hang;
        }
        if le == ch.len() {
            return out;
        }
        ls = le + 1;
    }
}

pub fn row_of(rows: &[Row], cur: usize) -> usize {
    rows.iter().position(|r| cur >= r.start && (cur < r.end || cur == r.end && r.hard)).unwrap_or(rows.len() - 1)
}

/// How well `q` matches `name`, and which characters matched.
fn fuzzy(q: &str, name: &str) -> Option<(i32, Vec<usize>)> {
    if q.is_empty() {
        return Some((0, vec![]));
    }
    let (q, n) = (q.to_lowercase(), name.to_lowercase());
    let base = n.rfind('/').map_or(0, |i| i + 1);
    let at = |i: usize| (i..i + q.len()).collect::<Vec<_>>();
    if n[base..].starts_with(&q) {
        return Some((100, at(base)));
    }
    if let Some(i) = n[base..].find(&q) {
        let b = n.as_bytes()[(base + i).saturating_sub(1)];
        return Some((if b == b'-' || b == b'_' { 90 } else { 70 }, at(base + i)));
    }
    if let Some(i) = n.find(&q) {
        return Some((60, at(i)));
    }
    let (mut pos, mut from) = (vec![], 0);
    for c in q.chars() {
        let i = n[from..].find(c)? + from;
        pos.push(i);
        from = i + c.len_utf8();
    }
    let spread = (pos[pos.len() - 1] - pos[0]) as i32;
    (spread < 3 * q.len() as i32 + 4).then_some((40 - spread, pos))
}

impl Comp {
    pub fn set(&mut self, cells: Cells) {
        self.cur = cells.len();
        self.cells = cells;
        self.hist = None;
        self.closed = None;
    }

    pub fn save(&mut self) {
        if self.undo.last().is_none_or(|(c, _)| *c != self.cells) {
            self.undo.push((self.cells.clone(), self.cur));
        }
        self.redo.clear();
    }

    pub fn line(&self, at: usize) -> (usize, usize) {
        let s = self.cells[..at].iter().rposition(Cell::is_nl).map_or(0, |i| i + 1);
        let e = self.cells[at..].iter().position(Cell::is_nl).map_or(self.cells.len(), |i| i + at);
        (s, e)
    }

    /// Whether `at` is inside a fenced block or inline code.
    pub fn in_code(&self, at: usize) -> bool {
        let before: String = flat(&self.cells[..at]).iter().collect();
        let fences = before.split('\n').filter(|l| l.trim_start().starts_with("```")).count();
        let line = before.rsplit('\n').next().unwrap_or("");
        fences % 2 == 1 || line.matches('`').count() % 2 == 1
    }

    /// The word being typed at the cursor when it starts with `/`, `$` or `@`.
    fn token(&self) -> Option<(usize, usize)> {
        let stop = |c: &Cell| c.is_space() || matches!(c, Cell::Chip(..));
        let s = self.cells[..self.cur].iter().rposition(stop).map_or(0, |i| i + 1);
        let e = self.cells[self.cur..].iter().position(stop).map_or(self.cells.len(), |i| i + self.cur);
        (e > s && !self.in_code(s)).then_some((s, e))
    }

    pub fn popover(&self, normal: bool) -> Option<Pop> {
        if normal || self.psel.is_some() {
            return None;
        }
        // `/model ` completes its argument
        if self.cells.first() == Some(&Cell::Chip(Kind::Command, "/model".into())) && self.cells.get(1) == Some(&Cell::Ch(' ')) && !self.cells[2..].iter().any(Cell::is_space) {
            let q = text_of(&self.cells[2..]);
            if self.closed == Some(2) || MODELS.iter().any(|m| m.name == q) {
                return None;
            }
            return Self::build(2, self.cells.len(), &q, MODELS.iter().collect(), " Models ");
        }
        let (start, end) = self.token()?;
        if self.closed == Some(start) || self.cur == start {
            return None;
        }
        let q = text_of(&self.cells[start + 1..self.cur]);
        let of = |f: &dyn Fn(&Entry) -> bool| ENTRIES.iter().filter(|e| f(e)).collect::<Vec<_>>();
        let first = start == 0 && !self.question;
        let (list, title) = match self.cells[start] {
            Cell::Ch('/') if first => (of(&|e| e.kind != Kind::File), " Commands and skills "),
            Cell::Ch('/' | '$') => (of(&|e| e.kind == Kind::Skill), " Skills "),
            Cell::Ch('@') => (of(&|e| e.kind == Kind::File), " Files "),
            _ => return None,
        };
        Self::build(start, end, &q, list, title)
    }

    fn build(start: usize, end: usize, q: &str, list: Vec<&'static Entry>, title: &'static str) -> Option<Pop> {
        let mut hits: Vec<_> = list.into_iter().filter_map(|e| fuzzy(q, e.name).map(|(s, p)| (s, e, p))).collect();
        hits.sort_by_key(|(s, _, _)| -s);
        let items: Vec<_> = hits.into_iter().map(|(_, e, p)| (e, p)).collect();
        (!items.is_empty()).then_some(Pop { start, end, items, title })
    }

    pub fn accept(&mut self, p: &Pop, i: usize) {
        let e = p.items[i.min(p.items.len() - 1)].0;
        self.save();
        let new: Cells = if p.title == " Models " {
            e.name.chars().map(Cell::Ch).collect()
        } else {
            let sigil = match e.kind {
                Kind::Command => '/',
                Kind::Skill => '$',
                _ => '@',
            };
            vec![Cell::Chip(e.kind, format!("{sigil}{}", e.name))]
        };
        let n = new.len();
        self.cells.splice(p.start..p.end, new);
        self.cur = p.start + n;
        if self.cells.get(self.cur).is_none_or(|c| !c.is_space()) {
            self.cells.insert(self.cur, Cell::Ch(' '));
        }
        self.cur += 1;
        self.sel = 0;
    }

    /// A known name typed by hand becomes a chip once a space or newline ends it.
    pub fn chipify(&mut self) {
        if let Some((s, e)) = self.token().filter(|(_, e)| *e == self.cur) {
            if let Some(c) = chip_for(&text_of(&self.cells[s..e]), s == 0 && !self.question) {
                self.cells.splice(s..e, [c]);
                self.cur = s + 1;
            }
        }
    }

    pub fn newline(&mut self) {
        self.save();
        self.chipify();
        let (s, e) = self.line(self.cur);
        let line: String = flat(&self.cells[s..e]).iter().collect();
        let mut next = String::new();
        if self.in_code(self.cur) {
            next = line.chars().take_while(|c| *c == ' ').collect();
        } else if let Some(m) = marker(&line).filter(|m| self.cur - s >= m[0].chars().count()) {
            if line.chars().count() == m[0].chars().count() {
                // a second newline on an empty item ends the list
                self.cells.drain(s..e);
                self.cur = s;
                return;
            }
            next = match (m.get(2), m.get(4)) {
                (Some(b), _) => format!("{}{} {}", &m[1], b.as_str(), if m.get(3).is_some() { "[ ] " } else { "" }),
                (_, Some(n)) => format!("{}{}{} ", &m[1], n.as_str().parse::<u64>().unwrap_or(0) + 1, &m[5]),
                _ => m[0].into(),
            };
        }
        self.insert(&format!("\n{next}"));
    }

    pub fn insert(&mut self, s: &str) {
        let c: Cells = s.chars().map(Cell::Ch).collect();
        let n = c.len();
        self.cells.splice(self.cur..self.cur, c);
        self.cur += n;
    }

    pub fn recall(&mut self, older: bool) {
        let mut all: Vec<Cells> = self.log.iter().rev().cloned().collect();
        all.extend(history().iter().map(|h| parse(h)));
        let next = match (self.hist, older) {
            (None, true) => {
                self.hist_draft = self.cells.clone();
                0
            }
            (Some(i), true) => (i + 1).min(all.len() - 1),
            (Some(0), false) => {
                let d = std::mem::take(&mut self.hist_draft);
                self.set(d);
                return;
            }
            (Some(i), false) => i - 1,
            (None, false) => return,
        };
        self.set(all[next].clone());
        self.hist = Some(next);
    }

    pub fn load_scene(&mut self, scene: usize, h: &Caps) {
        *self = Comp::default();
        let q = |s: &str, state| Pend { cells: parse(s), state };
        let sent = if h.steer { PState::Sent } else { PState::Queued };
        match scene {
            0 => self.suggestion = Some("run the full nextest suite, then update the PR description"),
            1 => {
                self.working = true;
                self.pend = vec![q("use $tdd for the regression test, and put the fake holder in @crates/stead-cli/tests/common/fake_steady.rs", sent), q("after clippy, run the full nextest suite", PState::Queued), q("then update the PR description:\n- what raced\n- how the holder exit is awaited", PState::Queued)];
            }
            2 => {
                self.working = true;
                self.question = true;
                self.pend = vec![q("after that, run the full nextest suite", PState::Queued), q("then update the PR description", PState::Queued)];
            }
            3 => {
                self.limited = true;
                self.pend = vec![q("after clippy, run the full nextest suite", PState::Queued)];
            }
            4 => {
                self.log.push(parse("/review the branch with $code-review and check @docs/roadmap.md"));
                self.set(parse("# Fix the worktree race\n\nUse $tdd here. The bug is in @crates/stead-daemon/src/database/threads.rs, where **archive** runs *before* the holder exits. `$HOME` stays plain in code.\n\n- wait on the holder's exit event, not a timer, since the timer is what made this flaky\n- retry removal once on `EBUSY`\n\n```rust\nholder.wait_for_exit().await?;\nremove_worktree(&path)?;\n```\n\n> See [the ADR](docs/adr/0007.md) for why each holder is its own process.\n\n1. write the test\n2. fix it"));
            }
            _ => {}
        }
    }
}
