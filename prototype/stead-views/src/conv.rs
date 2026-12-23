//! PROTOTYPE conversation (soodoh/stead#445): an agent working, in the
//! real Thread view, over a scripted Turn. One setting per kind of thing; the first round's
//! A, B and C are combinations of them. Throwaway.

use crate::comp::{Comp, SIZES};
use crate::md;
use crate::sim::*;
use crate::ui::{hit, trunc};
use crate::{App, Focus, Hit, Obj};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const DIM: Color = Color::DarkGray;
const ACCENT: Color = Color::Cyan;
type L = Line<'static>;
type S = Span<'static>;

pub const THINKING: usize = 0;
pub const TOOLS: usize = 1;
pub const OUTPUT: usize = 2;
pub const SUBAGENTS: usize = 3;
pub const MESSAGES: usize = 4;
pub const FINISHED: usize = 5;
pub const NAMES: [&str; 6] = ["thinking", "tools", "output", "subagents", "messages", "finished"];
pub const VALUES: [&[&str]; 6] = [&["collapse", "show", "hide"], &["group", "list", "failed", "hide"], &["inline", "panel", "hide"], &["rows", "cards", "hide"], &["show", "hide"], &["fold", "keep_messages", "open"]];
/// Only the menu knows these: choosing one writes the six keys.
pub const PRESETS: [(&str, [usize; 6]); 4] = [("default", [0; 6]), ("panel", [0, 0, 1, 0, 0, 0]), ("full", [1, 1, 0, 0, 0, 2]), ("zen", [2, 3, 2, 2, 1, 0])];
pub const MOTION: [&str; 3] = ["full", "reduced", "off"];

/// What a drawn line belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Key {
    /// A finished stretch of a Turn, by its first item.
    Work(u32),
    Group(u32),
    It(u32),
}

pub struct Row {
    l: L,
    k: Option<Key>,
}

#[derive(Default)]
pub struct Tl {
    pub sim: Sim,
    pub scene: usize,
    /// The six keys of [conversation], as indexes into VALUES.
    pub set: [usize; 6],
    pub motion: usize,
    pub menu: Option<usize>,
    pub find: Option<String>,
    pub query: String,
    pub at: usize,
    pub rate: usize,
    pub paused: bool,
    pub lines: usize,
    pub open: HashMap<Key, bool>,
    pub sel: Option<Key>,
    /// The first line on screen while reading back; None follows the newest.
    pub hold: Cell<Option<usize>>,
    /// While reading back, nothing that was on screen folds: levels are judged as of then.
    pub fold_t: Cell<Option<f64>>,
    /// After opening something: keep it on this screen row.
    pub anchor: Cell<Option<(Key, usize)>>,
    /// The Subagent whose own conversation is shown.
    pub scope: Option<u32>,
    pub list: Option<usize>,
    pub keys: RefCell<Vec<Option<Key>>>,
    pub pend_g: bool,
    pub busy: bool,
    pub was_working: bool,
    pub bytes: f64,
    pub fps: f64,
}

pub fn dur(ms: f64) -> String {
    let s = (ms / 1e3).max(0.0) as u64;
    if s < 60 { format!("{s}s") } else { format!("{}m {:02}s", s / 60, s % 60) }
}

/// A light band moving over dim text. Only the terminal's own foreground and dark grey, so
/// it works on any 16-colour theme, light or dark.
fn shimmer(s: &str, tl: &Tl) -> Vec<S> {
    if tl.motion > 0 {
        return vec![s.to_string().into()];
    }
    let n = s.chars().count() as f64;
    let at = (tl.sim.t / 1e3 * 22.0).rem_euclid(n + 14.0) - 5.0;
    let mut out: Vec<S> = vec![];
    for (i, c) in s.chars().enumerate() {
        let d = (i as f64 - at).abs();
        let st = if d < 1.5 { Style::new().bold() } else if d < 4.0 { Style::new() } else { Style::new().fg(DIM) };
        match out.last_mut() {
            Some(l) if l.style == st => l.content.to_mut().push(c),
            _ => out.push(Span::styled(c.to_string(), st)),
        }
    }
    out
}
fn spin(tl: &Tl) -> S {
    let g = match tl.motion {
        0 => ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][(tl.sim.t / 90.0).max(0.0) as usize % 10],
        1 => ["⠋", "⠹", "⠴", "⠇"][(tl.sim.t / 500.0).max(0.0) as usize % 4],
        _ => "●",
    };
    g.fg(Color::Yellow)
}

fn verb(t: Tool, live: bool) -> &'static str {
    match (t, live) {
        (Tool::Run, _) => "$ ",
        (Tool::Shell, _) => "$ ",
        (Tool::Read, true) => "Reading ",
        (Tool::Read, _) => "Read ",
        (Tool::Search, true) => "Searching ",
        (Tool::Search, _) => "Search ",
        (Tool::Edit, true) => "Editing ",
        (Tool::Edit, _) => "Edit ",
        (Tool::Mcp, _) => "",
        (Tool::Web, _) => "Fetch ",
    }
}
/// Paths lose their start, since the file name matters most.
fn arg(t: Tool, a: &str, w: usize) -> String {
    let n = a.chars().count();
    if n > w && matches!(t, Tool::Read | Tool::Edit) { format!("…{}", a.chars().skip(n + 1 - w.max(1)).collect::<String>()) } else { trunc(a, w) }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// "Thought for 7s, read 4 files, ran 2 commands"
fn summary(items: &[&It], t: f64) -> String {
    let mut parts: Vec<String> = vec![];
    let mut seen: Vec<u8> = vec![];
    for i in items {
        let class = match i.k {
            K::Think(_) => 100,
            K::Agent { .. } => 101,
            K::Call { tool, .. } => tool as u8,
            _ => continue,
        };
        if seen.contains(&class) {
            continue;
        }
        seen.push(class);
        let same: Vec<&&It> = items.iter().filter(|x| matches!(x.k, K::Think(_)) && class == 100 || matches!(x.k, K::Agent { .. }) && class == 101 || matches!(x.k, K::Call { tool, .. } if tool as u8 == class)).collect();
        let mut args: Vec<&str> = same.iter().filter_map(|x| if let K::Call { arg, .. } = x.k { Some(arg) } else { None }).collect();
        args.sort();
        args.dedup();
        let n = same.len();
        parts.push(match i.k {
            K::Think(_) => format!("thought for {}", dur(same.iter().map(|x| x.e.min(t) - x.s).sum())),
            K::Agent { .. } => format!("ran {}", plural(n, "agent", "agents")),
            K::Call { tool, .. } => match tool {
                Tool::Read => format!("read {}", plural(args.len(), "file", "files")),
                Tool::Edit => format!("edited {}", plural(args.len(), "file", "files")),
                Tool::Search => format!("searched {}", if n == 1 { "once".into() } else { format!("{n} times") }),
                Tool::Run => format!("ran {}", plural(n, "command", "commands")),
                Tool::Shell => format!("started {}", plural(n, "background shell", "background shells")),
                Tool::Mcp => format!("called {}", plural(n, "MCP tool", "MCP tools")),
                Tool::Web => format!("fetched {}", plural(n, "page", "pages")),
            },
            _ => unreachable!(),
        });
    }
    let s = parts.join(", ");
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn failed(i: &It, t: f64) -> bool {
    matches!(i.k, K::Call { ok: false, .. }) && i.e <= t
}

struct R<'a> {
    tl: &'a Tl,
    /// Content is as of `t`; what counts as finished is as of `ft`.
    t: f64,
    ft: f64,
    lines: usize,
    out: Vec<Row>,
}

impl<'a> R<'a> {
    fn push(&mut self, ind: usize, l: L, k: Option<Key>) {
        let mut v: Vec<S> = vec![" ".repeat(ind).into()];
        v.extend(l.spans);
        self.out.push(Row { l: Line::from(v), k });
    }
    fn gap(&mut self) {
        if self.out.last().is_some_and(|r| r.l.width() > 0) {
            self.out.push(Row { l: Line::from(""), k: None });
        }
    }
    fn is_open(&self, k: Key) -> bool {
        self.tl.open.get(&k).copied().unwrap_or(false)
    }
    /// Finished as far as folding goes. What began after the reader scrolled up folds normally.
    fn over(&self, s: f64, e: f64) -> bool {
        e <= self.t && (e <= self.ft || s > self.ft)
    }

    /// A thought: its own section. Live it shows its last lines, then folds to one.
    fn think(&mut self, i: &It, ind: usize, w: usize, all: bool) {
        let key = Key::It(i.id);
        let k = Some(key);
        let full = self.tl.set[THINKING] == 1 && !all;
        let open = self.tl.open.get(&key).copied().unwrap_or(full);
        let (txt, _) = self.tl.sim.text(i);
        let over = self.over(i.s, i.e);
        let time = dur(i.e.min(self.t) - i.s);
        let mut v = vec![];
        if i.e > self.t {
            v.extend(shimmer("Thinking", self.tl));
            v.push(format!(" · {time}").fg(DIM));
        } else {
            v.push(format!("Thought for {time}{}", if open { " ⌄" } else { " ›" }).fg(DIM));
        }
        self.push(ind, Line::from(v), k);
        if open || !over {
            let ls = md::plain(txt.trim_end(), Style::new().fg(DIM).italic(), w.saturating_sub(ind + 2));
            let skip = if open { 0 } else { ls.len().saturating_sub(3) };
            for l in ls.into_iter().skip(skip).filter(|l| l.width() > 0) {
                self.push(ind + 2, l, k);
            }
        }
    }

    fn call(&mut self, i: &It, ind: usize, w: usize, rail: &str) {
        let k = Some(Key::It(i.id));
        let live = i.e > self.t;
        let open = self.is_open(Key::It(i.id));
        let w = w.saturating_sub(ind + rail.chars().count());
        let time = dur(i.e.min(self.t) - i.s);
        let rail_s = || S::from(rail.to_string()).fg(DIM);
        let K::Call { tool, arg: a, meta, out, ok } = &i.k else { return };
        let bad = !ok && !live;
        let v1 = verb(*tool, live);
        let long = live || i.e - i.s >= 2000.0;
        let right = match (long, live || meta.is_empty()) {
            (true, true) => time,
            (false, true) => String::new(),
            (true, _) => format!("{meta} · {time}"),
            _ => meta.to_string(),
        };
        let room = w.saturating_sub(v1.chars().count() + right.chars().count() + 3);
        let a = arg(*tool, a, room);
        let mut v = vec![rail_s()];
        let used = 2 + v1.chars().count() + a.chars().count();
        if live {
            v.extend([spin(self.tl), " ".into()]);
            v.extend(shimmer(&format!("{v1}{a}"), self.tl));
        } else {
            v.push(if bad { "✗ ".fg(Color::Red) } else { "  ".into() });
            v.push(v1.fg(DIM));
            v.push(if bad { a.fg(Color::Red) } else { a.fg(Color::Gray) });
        }
        v.push(" ".repeat(w.saturating_sub(used + right.chars().count())).into());
        v.push(right.fg(if bad { Color::Red } else { DIM }));
        self.push(ind, Line::from(v), k);
        // live output is for commands only
        if open || live && self.tl.set[OUTPUT] == 0 && *tool == Tool::Run {
            let out: Vec<&str> = if live { self.sofar(i, out) } else { out.clone() };
            let skip = out.len().saturating_sub(if open { 40 } else { self.lines });
            for o in &out[skip..] {
                self.push(ind, Line::from(vec![rail_s(), "  │ ".fg(DIM), outline(o, *tool, w.saturating_sub(4))]), k);
            }
        }
    }

    fn sofar(&self, i: &It, out: &[&'static str]) -> Vec<&'static str> {
        let p = ((self.t - i.s) / (i.e - i.s).max(1.0) * 1.15).clamp(0.0, 1.0);
        out[..(p * out.len() as f64) as usize].to_vec()
    }

    /// Consecutive calls.
    fn group(&mut self, g: &[&It], ind: usize, w: usize, last: bool, turn_over: bool, all: bool) {
        let t = self.t;
        let mode = if all && self.tl.set[TOOLS] > 1 { 0 } else { self.tl.set[TOOLS] };
        let shell = |i: &It| matches!(i.k, K::Call { tool: Tool::Shell, .. });
        match mode {
            3 => return,
            2 => {
                for i in g.iter().filter(|i| i.e > t && !shell(i) || failed(i, t)) {
                    self.call(i, ind, w, "");
                }
                return;
            }
            1 if all || !turn_over || self.tl.set[FINISHED] == 2 => {
                for (x, i) in g.iter().enumerate() {
                    self.call(i, ind, w, if g.len() == 1 { "" } else if x == 0 { "╭ " } else if x + 1 == g.len() && i.e <= t { "╰ " } else { "│ " });
                }
                return;
            }
            _ => {}
        }
        let k = Key::Group(g[0].id);
        let done = (!last || turn_over) && self.over(g[0].s, g.iter().map(|i| i.e).fold(f64::MIN, f64::max).min(t));
        let open = self.is_open(k);
        let bad = g.iter().filter(|i| failed(i, t)).count();
        let live: Vec<&It> = if done { vec![] } else { g.iter().filter(|i| i.e > t && !shell(i)).copied().collect() };
        let past: Vec<&It> = g.iter().filter(|i| i.e <= t || shell(i)).copied().collect();
        let tail = if bad > 0 { format!(" · {bad} failed") } else { String::new() };
        let room = w.saturating_sub(ind + 3 + tail.chars().count());
        let panel = self.tl.set[OUTPUT] == 1;
        let mut head: Vec<S> = vec![];
        if let (true, Some(K::Call { tool, arg: a, .. })) = (panel, live.first().map(|i| &i.k)) {
            let v = verb(*tool, true);
            let s = if past.is_empty() { format!("{v}{a}") } else { format!("{} · {}{a}", summary(&past, t), v.to_lowercase()) };
            head.extend(shimmer(&trunc(&s, room), self.tl));
        } else if !past.is_empty() {
            head.push(trunc(&summary(&past, t), room).fg(DIM));
        }
        if !head.is_empty() {
            head.push(tail.fg(Color::Red));
            head.push(if open { " ⌄" } else { " ›" }.fg(DIM));
            self.push(ind, Line::from(head), Some(k));
        }
        if open {
            for i in g {
                self.call(i, ind + 2, w, "");
            }
            return;
        }
        // failures stay visible
        for i in past.iter().filter(|i| failed(i, t)) {
            self.call(i, ind, w, "");
        }
        if panel {
            return;
        }
        // the finished command's output stays a moment, so it doesn't blink away
        if let Some(K::Call { tool: Tool::Run, out, .. }) = g.last().filter(|i| live.is_empty() && last && !turn_over && self.tl.set[OUTPUT] == 0 && i.e <= t && i.e + 700.0 > t).map(|i| &i.k) {
            for o in &out[out.len().saturating_sub(self.lines)..] {
                self.push(ind, Line::from(vec!["  │ ".fg(DIM), outline(o, Tool::Run, w.saturating_sub(ind + 4)).fg(DIM)]), Some(k));
            }
        }
        for i in live {
            self.call(i, ind, w, "");
        }
    }

    fn kids(&self, id: u32) -> Vec<&'a It> {
        let t = self.t;
        self.tl.sim.items.iter().filter(|i| i.parent == Some(id) && i.s <= t).collect()
    }

    /// What an agent is doing now, or its result.
    fn activity(&self, i: &It) -> String {
        let K::Agent { result, stopped, .. } = &i.k else { return String::new() };
        if i.e <= self.t {
            return if *stopped { "stopped".into() } else { result.to_string() };
        }
        self.kids(i.id).last().map_or("Starting".into(), |x| doing(x))
    }

    fn mark(&self, i: &It) -> S {
        match i.k {
            K::Agent { stopped: true, .. } if i.e <= self.t => "◼".fg(Color::Yellow),
            _ if i.e <= self.t => "✓".fg(Color::Green),
            _ => spin(self.tl),
        }
    }

    /// Name, activity or result, model and time. The activity shortens first, then the model goes.
    fn agent_row(&mut self, i: &It, ind: usize, w: usize, tree: &str) {
        let K::Agent { name, model, .. } = &i.k else { return };
        let time = dur(i.e.min(self.t) - i.s);
        let right = if w >= 56 { format!("{model} · {time:>3}") } else { time };
        let room = w.saturating_sub(ind + tree.chars().count() + 3 + right.chars().count());
        let n = trunc(name, room.min(if w > 90 { 44 } else { (room * 3 / 5).max(16) }));
        let act = trunc(&self.activity(i), room.saturating_sub(n.chars().count() + 2));
        let pad = room.saturating_sub(n.chars().count() + act.chars().count() + 2);
        let l = Line::from(vec![S::from(tree.to_string()).fg(DIM), self.mark(i), " ".into(), n.into(), "  ".into(), act.fg(DIM), " ".repeat(pad + 1).into(), right.fg(DIM)]);
        self.push(ind, l, Some(Key::It(i.id)));
    }

    /// `o`: the last lines of what the agent has been doing.
    fn peek(&mut self, i: &It, ind: usize, w: usize) {
        if !self.is_open(Key::It(i.id)) {
            return;
        }
        let mut ls: Vec<S> = vec![];
        for x in self.kids(i.id) {
            ls.push(trunc(&doing(x), w.saturating_sub(ind + 2)).fg(DIM));
            if let K::Call { tool: Tool::Run, out, .. } = &x.k {
                if x.e > self.t {
                    ls.extend(self.sofar(x, out).iter().map(|o| outline(&format!("  {o}"), Tool::Run, w.saturating_sub(ind + 2))));
                }
            }
        }
        let skip = ls.len().saturating_sub(self.tl.lines);
        for l in ls.into_iter().skip(skip) {
            self.push(ind, Line::from(vec!["│ ".fg(DIM), l]), Some(Key::It(i.id)));
        }
    }

    fn tree(&mut self, i: &It, ind: usize, w: usize, depth: usize) {
        let kids: Vec<&It> = self.kids(i.id).into_iter().filter(|x| matches!(x.k, K::Agent { .. })).collect();
        for (n, k) in kids.iter().enumerate() {
            let t = format!("{}{}", "  ".repeat(depth), if n + 1 == kids.len() { "└ " } else { "├ " });
            self.agent_row(k, ind, w, &t);
            self.peek(k, ind + 2 * depth + 4, w);
            self.tree(k, ind, w, depth + 1);
        }
    }

    fn agents(&mut self, a: &[&It], ind: usize, w: usize, all: bool) {
        let mode = self.tl.set[SUBAGENTS];
        if mode == 2 && !all {
            return;
        }
        for i in a {
            let K::Agent { name, model, .. } = &i.k else { continue };
            if mode != 1 || self.over(i.s, i.e) {
                self.agent_row(i, ind, w, "");
                self.peek(i, ind + 2, w);
                self.tree(i, ind, w, 1);
                continue;
            }
            let k = Some(Key::It(i.id));
            let cw = w - ind;
            let c = if i.e > self.t { Color::Yellow } else { DIM };
            let right = format!("{model} · {} ", dur(i.e.min(self.t) - i.s));
            let n = trunc(name, cw.saturating_sub(right.chars().count() + 9));
            let fill = cw.saturating_sub(n.chars().count() + right.chars().count() + 7);
            self.push(ind, Line::from(vec!["╭ ".fg(c), self.mark(i), " ".into(), n.bold(), " ".into(), "─".repeat(fill).fg(c), " ".into(), right.fg(DIM), "╮".fg(c)]), k);
            let from = self.out.len();
            let act = trunc(&self.activity(i), cw - 5);
            self.push(0, Line::from(vec!["  ".into(), act.fg(DIM)]), k);
            self.peek(i, 2, cw - 3);
            self.tree(i, 2, cw - 3, 0);
            for r in &mut self.out[from..] {
                let used = r.l.width();
                let mut v = vec![" ".repeat(ind).into(), "│".fg(c)];
                v.append(&mut r.l.spans);
                v.push(" ".repeat((cw - 2).saturating_sub(used)).into());
                v.push("│".fg(c));
                r.l = Line::from(v);
            }
            self.push(ind, Line::from(format!("╰{}╯", "─".repeat(cw - 2)).fg(c)), k);
        }
    }

    fn text(&mut self, i: &It, ind: usize, w: usize) {
        let (s, done) = self.tl.sim.text(i);
        for l in md::render(&s, w - ind, !done) {
            self.push(ind, l, Some(Key::It(i.id)));
        }
    }

    /// Text, thoughts, calls and agents in order. `all`: opened by hand, so nothing is hidden.
    fn body(&mut self, items: &[&It], ind: usize, w: usize, turn_over: bool, all: bool) {
        let class = |i: &It| match i.k {
            K::Agent { .. } => 1,
            K::Call { .. } => 2,
            K::Think(_) => 3,
            _ => 0,
        };
        // hidden thoughts don't split the calls around them
        let items: Vec<&It> = items.iter().filter(|i| all || self.tl.set[THINKING] != 2 || class(i) != 3).copied().collect();
        let mut n = 0;
        let mut stacked = false;
        while n < items.len() {
            let i = items[n];
            let c = class(i);
            let mut m = n + 1;
            while m < items.len() && (c == 1 || c == 2) && class(items[m]) == c {
                m += 1;
            }
            let g = &items[n..m];
            let before = self.out.len();
            // thoughts and calls sit together; everything else gets a blank line
            if !(stacked && c >= 2) {
                self.gap();
            }
            let from = self.out.len();
            match (&i.k, c) {
                (K::Say(_), _) => self.text(i, ind, w),
                (K::Notice(s), _) => self.push(ind, Line::from(vec!["! ".fg(Color::Yellow).bold(), trunc(s, w - ind - 2).fg(Color::Yellow)]), Some(Key::It(i.id))),
                (_, 1) => self.agents(g, ind, w, all),
                (_, 3) => self.think(i, ind, w, all),
                _ => self.group(g, ind, w, m == items.len(), turn_over, all),
            }
            if self.out.len() == from {
                self.out.truncate(before);
            } else {
                stacked = c >= 2;
            }
            if c == 0 && !self.tl.sim.text(i).1 {
                return;
            }
            n = m;
        }
    }

    fn segment(&mut self, seg: &[&It], w: usize, end: f64, turn: &Turn, look: usize) {
        let mut seg = seg;
        if let Some(K::User(c)) = seg.first().map(|i| &i.k) {
            self.gap();
            for l in crate::compui::bubble(c, w, look, None, false) {
                self.push(0, l, Some(Key::It(seg[0].id)));
            }
            seg = &seg[1..];
        }
        if seg.is_empty() {
            return;
        }
        let turn_over = self.over(turn.s, turn.e);
        // a reply finished before a steer counts as that stretch's reply
        let part = end < turn.e;
        let reply = seg.last().filter(|i| matches!(i.k, K::Say(_)) && (turn_over || part)).copied();
        let shown: Vec<&It> = seg.iter().filter(|i| self.tl.set[MESSAGES] == 0 || !matches!(i.k, K::Say(_)) || reply.is_some_and(|r| r.id == i.id)).copied().collect();
        if !turn_over {
            return self.body(&shown, 0, w, false, false);
        }
        let k = Key::Work(seg[0].id);
        let start = self.tl.sim.items.iter().rfind(|i| matches!(i.k, K::User(_)) && i.parent.is_none() && i.s <= seg[0].s).map_or(seg[0].s, |i| i.s);
        let bad = seg.iter().filter(|i| failed(i, self.t)).count();
        let ag = seg.iter().filter(|i| matches!(i.k, K::Agent { .. })).count();
        let word = if turn.stopped && !part { "Stopped after" } else { "Worked for" };
        let mut head = vec![format!("{word} {}", dur(end - start)).fg(DIM)];
        if ag > 0 {
            head.push(format!(" · {}", plural(ag, "agent", "agents")).fg(DIM));
        }
        if bad > 0 {
            head.push(format!(" · {bad} failed").fg(Color::Red));
        }
        if !part && start > turn.s + 1.0 {
            head.push(format!(" · {} in all", dur(turn.e - turn.s)).fg(DIM));
        }
        if self.tl.set[FINISHED] > 0 {
            // everything stays where it was, and the total goes under it
            self.body(&shown, 0, w, true, false);
            self.gap();
            self.push(0, Line::from(head), None);
            return;
        }
        let work: Vec<&It> = seg.iter().filter(|i| reply.is_none_or(|r| r.id != i.id)).copied().collect();
        let open = self.is_open(k);
        if !work.is_empty() {
            self.gap();
            head.push(if open { " ⌄" } else { " ›" }.fg(DIM));
            self.push(0, Line::from(head), Some(k));
            if open {
                self.body(&work, 2, w, true, true);
            }
        }
        if let Some(r) = reply {
            self.gap();
            self.text(r, 0, w);
        }
    }
}

/// One line for what an agent is doing.
fn doing(x: &It) -> String {
    match &x.k {
        K::Think(_) => "Thinking".into(),
        K::Say(_) => "Writing its reply".into(),
        K::Call { tool, arg, .. } => format!("{}{arg}", verb(*tool, true)),
        K::Agent { name, .. } => format!("Waiting for {name}"),
        _ => String::new(),
    }
}

fn outline(o: &str, tool: Tool, w: usize) -> S {
    let s = trunc(o, w);
    let t = o.trim_start();
    if tool == Tool::Edit && o.starts_with('+') {
        s.fg(Color::Green)
    } else if tool == Tool::Edit && o.starts_with('-') || t.starts_with("FAIL") || t.starts_with("error") {
        s.fg(Color::Red)
    } else {
        s.fg(DIM)
    }
}

fn renderer(tl: &Tl, h: u16) -> R<'_> {
    let t = tl.sim.t;
    R { tl, t, ft: tl.fold_t.get().unwrap_or(t), lines: tl.lines.min(usize::from(h / 4).max(2)), out: vec![] }
}

fn rows(app: &App, w: usize, h: u16) -> Vec<Row> {
    let tl = &app.tl;
    let sim = &tl.sim;
    let mut r = renderer(tl, h);
    let look = app.pvars.chip;
    if let Some(id) = tl.scope {
        let Some(a) = sim.get(id) else { return r.out };
        let K::Agent { name, model, .. } = &a.k else { return r.out };
        r.push(0, Line::from(vec!["‹ h back  ".fg(ACCENT), r.mark(a), " ".into(), trunc(name, w.saturating_sub(34)).bold(), format!("  {model} · {}", dur(a.e.min(r.t) - a.s)).fg(DIM)]), None);
        let kids = r.kids(id);
        // its own page always shows its work
        let over = r.over(a.s, a.e);
        r.body(&kids, 0, w, over, true);
        return r.out;
    }
    let items: Vec<&It> = sim.items.iter().filter(|i| i.parent.is_none() && i.s <= r.t).collect();
    let cuts: Vec<usize> = (0..items.len()).filter(|n| *n == 0 || matches!(items[*n].k, K::User(_))).chain([items.len()]).collect();
    for c in cuts.windows(2) {
        let seg = &items[c[0]..c[1]];
        let turn = sim.turn_at(seg[0].s);
        let next = items.get(c[1]).map(|i| i.s).filter(|s| *s < turn.e);
        r.segment(seg, w, next.unwrap_or(turn.e), turn, look);
    }
    if let Some(x) = sim.live() {
        r.gap();
        let thinking = tl.set[TOOLS] == 3;
        let mut v = vec![spin(tl), " ".into()];
        v.extend(shimmer(if thinking { "Thinking" } else { "Working" }, tl));
        v.push(format!(" · {}", dur(r.t - x.s)).fg(DIM));
        r.push(0, Line::from(v), None);
    }
    r.out
}

/// Agents and background shells running now, nested ones after their parent.
fn running(app: &App) -> Vec<(&It, usize)> {
    let sim = &app.tl.sim;
    let live = |i: &&It| i.s <= sim.t && i.e > sim.t && matches!(i.k, K::Agent { .. } | K::Call { tool: Tool::Shell, .. });
    let mut out = vec![];
    fn add<'a>(sim: &'a Sim, p: Option<u32>, d: usize, live: &dyn Fn(&&It) -> bool, out: &mut Vec<(&'a It, usize)>) {
        for i in sim.items.iter().filter(|i| i.parent == p).filter(|i| live(i)) {
            out.push((i, d));
            add(sim, Some(i.id), d + 1, live, out);
        }
    }
    add(sim, None, 0, &live, &mut out);
    out
}

/// Rows above the composer that belong to the conversation: B's live panel, and running work.
pub fn dock_h(app: &App, h: u16) -> u16 {
    let n = running(app).len() as u16;
    let list = if app.tl.list.is_some() { n.min(if h >= 30 { 8 } else { 4 }) } else { 0 };
    u16::from(n > 0) + list + panel_h(app, h)
}
fn panel_h(app: &App, h: u16) -> u16 {
    // it appears with the Turn's first command, then keeps its height until the Turn ends
    let ran = app.tl.sim.live().is_some_and(|x| command(app).is_some_and(|i| i.s >= x.s));
    if app.tl.set[OUTPUT] != 1 || !ran { 0 } else { app.tl.lines.min(usize::from(h / 5).max(2)) as u16 + 2 }
}
fn command(app: &App) -> Option<&It> {
    app.tl.sim.items.iter().rfind(|i| i.parent.is_none() && i.s <= app.tl.sim.t && matches!(i.k, K::Call { tool: Tool::Run, .. }))
}

pub fn draw_dock(f: &mut Frame, r: Rect, app: &App, h: u16) {
    let tl = &app.tl;
    let mut y = r.y;
    let ph = panel_h(app, h);
    let rn = renderer(tl, h);
    if ph > 0 {
        let b = Rect { height: ph.min(r.height), ..r };
        let sim = &tl.sim;
        let inner_w = usize::from(b.width) - 4;
        let mut title: Vec<S> = vec![];
        let mut body: Vec<L> = vec![];
        let mut time = String::new();
        if let Some((i, K::Call { tool, arg: a, out, .. })) = command(app).map(|i| (i, &i.k)) {
            let live = i.e > sim.t;
            let s = format!(" $ {} ", arg(*tool, a, inner_w.saturating_sub(12)));
            if live { title.extend(shimmer(&s, tl)) } else { title.push(s.fg(DIM)) }
            time = format!(" {} ", dur(i.e.min(sim.t) - i.s));
            let o = if live { rn.sofar(i, out) } else { out.clone() };
            body = o[o.len().saturating_sub(usize::from(ph - 2))..].iter().map(|x| Line::from(outline(x, *tool, inner_w))).collect();
        }
        let bl = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(DIM)).title(Line::from(title)).title(Line::from(time.fg(DIM)).right_aligned());
        let inner = bl.inner(b);
        f.render_widget(bl, b);
        f.render_widget(Paragraph::new(body), Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner });
        y += ph;
    }
    let run = running(app);
    if run.is_empty() || y >= r.y + r.height {
        return;
    }
    let ag = run.iter().filter(|x| matches!(x.0.k, K::Agent { .. })).count();
    let mut what = vec![];
    if ag > 0 {
        what.push(plural(ag, "agent", "agents"));
    }
    if run.len() > ag {
        what.push(plural(run.len() - ag, "background shell", "background shells"));
    }
    let key = if app.vim() { "C-Space g" } else { "C-z g" };
    let hint = if tl.list.is_some() { "Enter open · x stop · Esc close".to_string() } else { key.to_string() };
    let left = format!("{} running", what.join(", "));
    let mut v = vec![" ".into(), spin(tl), " ".into(), left.clone().into()];
    v.push(" ".repeat(usize::from(r.width).saturating_sub(left.chars().count() + hint.chars().count() + 4)).into());
    v.push(hint.fg(DIM));
    let rr = Rect { y, height: 1, ..r };
    f.render_widget(Line::from(v), rr);
    hit(app, rr, Hit::Running(usize::MAX));
    if let Some(sel) = tl.list {
        let sel = sel.min(run.len() - 1);
        let n = usize::from((r.y + r.height).saturating_sub(y + 1));
        let first = (sel + 1).saturating_sub(n);
        for (row, (x, (i, d))) in run.iter().enumerate().skip(first).take(n).enumerate() {
            let mut q = renderer(tl, h);
            let w = usize::from(r.width);
            match &i.k {
                K::Agent { .. } => q.agent_row(i, 3, w - 1, &if *d > 0 { format!("{}└ ", "  ".repeat(d - 1)) } else { String::new() }),
                _ => q.call(i, 3, w - 1, ""),
            }
            let mut l = q.out.remove(0).l;
            if x == sel {
                l.spans[0] = " ▌ ".fg(ACCENT);
                l = l.add_modifier(Modifier::BOLD);
            }
            let rr = Rect { y: y + 1 + row as u16, height: 1, ..r };
            f.render_widget(l, rr);
            hit(app, rr, Hit::Running(x));
        }
    }
}

pub fn draw(f: &mut Frame, log: Rect, app: &App, focused: bool) {
    let tl = &app.tl;
    if tl.hold.get().is_none() {
        tl.fold_t.set(None);
    } else if tl.fold_t.get().is_none() {
        tl.fold_t.set(Some(tl.sim.t));
    }
    let h = usize::from(log.height);
    let mut rs = rows(app, usize::from(log.width).saturating_sub(3), log.height);
    if tl.scope.is_none() {
        rs.push(Row { l: Line::from(""), k: None });
    }
    let max = rs.len().saturating_sub(h);
    if let Some((k, y)) = tl.anchor.take() {
        if let Some(l) = rs.iter().position(|r| r.k == Some(k)) {
            tl.hold.set(Some(l.saturating_sub(y)));
        }
    }
    // reaching the bottom follows again, unless copy mode is holding the page
    if tl.hold.get().is_some_and(|x| x >= max) && app.cc.borrow().is_none() {
        tl.hold.set(None);
    }
    let top = tl.hold.get().map_or(max, |x| x.min(max));
    let sel = tl.sel.filter(|_| focused);
    let lines: Vec<L> = rs
        .iter()
        .map(|r| {
            let mut v: Vec<S> = vec![if r.k.is_some() && r.k == sel { "▌ ".fg(ACCENT) } else { "  ".into() }];
            v.extend(r.l.spans.iter().cloned());
            Line::from(v)
        })
        .collect();
    *tl.keys.borrow_mut() = rs.iter().map(|r| r.k).collect();
    crate::convcopy::cache(app, log, &lines, top);
    f.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), log);
    crate::convcopy::overlay(f, app);
    if let Some(q) = &tl.find {
        let r = Rect { y: log.y + log.height - 1, height: 1, ..log };
        f.render_widget(Clear, r);
        f.render_widget(Line::from(vec!["  /".fg(ACCENT), q.clone().into(), "▏".fg(ACCENT)]), r);
    } else if tl.hold.get().is_some() && app.cc.borrow().is_none() {
        let new = tl.sim.items.iter().any(|i| i.parent == tl.scope && i.s <= tl.sim.t && tl.fold_t.get().is_some_and(|f| i.s > f));
        let s = if new { " ↓ new · G " } else { " ↓ newest · G " };
        let w = s.chars().count() as u16;
        let r = Rect { x: log.x + log.width.saturating_sub(w + 1), y: log.y + log.height - 1, width: w, height: 1 };
        f.render_widget(Clear, r);
        f.render_widget(s.fg(Color::Black).bg(ACCENT), r);
        hit(app, r, Hit::Newest);
    }
}

// ---------------- the clock and the keys ----------------

pub fn load(app: &mut App) {
    let tl = &mut app.tl;
    tl.sim = Sim::build(tl.scene, tl.rate);
    tl.open.clear();
    tl.sel = None;
    tl.hold.set(None);
    tl.scope = None;
    tl.list = None;
    tl.find = None;
    tl.lines = tl.lines.max(if tl.lines == 0 { 5 } else { 1 });
    tl.paused = false;
    tl.was_working = false;
    app.open(Obj::Thread(1));
    app.inbox.retain(|n| n.id != 1);
    app.comps.insert(1, Comp::default());
    *app.cc.borrow_mut() = None;
    app.vm().focus = Focus::Composer;
    app.vm().normal = false;
    tick(app, 0.0);
}

/// Advance by real time; the composer's pending messages and the script meet here.
pub fn tick(app: &mut App, dt: f64) {
    if app.tl.paused {
        app.tl.busy = false;
        return;
    }
    let mut c = app.comps.remove(&1).unwrap_or_default();
    // C-c in the composer stops the Turn
    if app.tl.was_working && !c.working && app.tl.sim.live().is_some() {
        app.tl.sim.stop();
    }
    let was = app.tl.sim.live().is_some();
    let smooth = app.tl.motion < 2;
    let (due, busy) = app.tl.sim.tick(dt, smooth);
    let sim = &mut app.tl.sim;
    use crate::comp::{parse, PState, Pend};
    for d in due {
        c.pend.push(Pend { cells: parse(d), state: PState::Sent });
    }
    if was && sim.live().is_some() {
        if let Some(at) = sim.boundary(dt) {
            if let Some(i) = c.pend.iter().position(|p| p.state == PState::Sent).filter(|_| c.edit.is_none()) {
                sim.read_steer(at, c.pend.remove(i).cells);
            }
        }
    }
    // the composer sent something outright: a new Turn, after stopping a running one
    for m in std::mem::take(&mut c.log) {
        if sim.live().is_some() {
            sim.stop();
        }
        sim.new_turn(m);
        app.tl.hold.set(None);
    }
    if was && sim.live().is_none() && c.edit.is_none() && !c.pend.is_empty() {
        let m = c.pend.remove(0).cells;
        sim.new_turn(m);
    }
    let live = sim.live().is_some();
    if was && !live {
        c.suggestion = Some("commit this and open a pull request");
    }
    c.working = live;
    app.tl.was_working = live;
    if live {
        c.suggestion = None;
    }
    app.tl.busy = busy;
    if app.tl.list.is_some() && running(app).is_empty() {
        app.tl.list = None;
    }
    app.comps.insert(1, c);
    app.with_comp(|_, _| ());
}

/// Milliseconds until the next frame is worth drawing.
pub fn frame_ms(tl: &Tl) -> f64 {
    let moving = !tl.paused && (tl.sim.live().is_some() || tl.busy || tl.sim.items.iter().any(|i| i.e > tl.sim.t && i.s <= tl.sim.t));
    match (moving, tl.motion) {
        (false, _) => 250.0,
        (_, 0) if tl.busy => 33.0,
        (_, 0) | (_, 1) if tl.busy || tl.motion == 0 => 66.0,
        _ => 200.0,
    }
}

pub fn skip(app: &mut App, ms: f64) {
    if ms < 0.0 {
        // backwards: replay from the start (messages typed here are lost)
        let to = app.tl.sim.t + ms;
        let (open, f) = (std::mem::take(&mut app.tl.open), app.v().focus);
        load(app);
        app.tl.open = open;
        app.vm().focus = f;
        if to > 0.0 {
            skip(app, to);
        }
        return;
    }
    let mut left = ms;
    while left > 0.0 {
        tick(app, left.min(50.0));
        left -= 50.0;
    }
}

pub fn proto(app: &mut App, n: u8) -> bool {
    let next = |x: &mut usize, len: usize| *x = (*x + 1) % len;
    let tl = &mut app.tl;
    match n {
        2 => tl.set = PRESETS[preset(tl).map_or(0, |p| (p + 1) % PRESETS.len())].1,
        3 => next(&mut tl.set[SUBAGENTS], 3),
        4 => next(&mut tl.motion, 3),
        6 => {
            next(&mut tl.scene, SCENES.len());
            load(app);
        }
        7 => next(&mut app.pvars.size, SIZES.len()),
        8 => tl.menu = if tl.menu.is_some() { None } else { Some(0) },
        9 => {
            next(&mut tl.rate, RATES.len());
            load(app);
        }
        10 => {
            if tl.sim.t >= tl.sim.end { load(app) } else { tl.paused = !tl.paused }
        }
        _ => return false,
    }
    app.toast = None;
    true
}

pub fn toggle_list(app: &mut App) {
    app.tl.list = if app.tl.list.is_some() { None } else if running(app).is_empty() { None } else { Some(0) };
    if app.tl.list.is_none() && running(app).is_empty() {
        app.toast = Some("No agents or background shells are running".into());
    }
}

/// Keys while the running-work list is open, whatever has focus.
pub fn list_key(app: &mut App, k: KeyEvent) -> bool {
    let Some(sel) = app.tl.list else { return false };
    let run: Vec<(u32, bool)> = running(app).iter().map(|(i, _)| (i.id, matches!(i.k, K::Agent { .. }))).collect();
    let sel = sel.min(run.len().saturating_sub(1));
    match k.code {
        KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => app.tl.list = Some((sel + 1).min(run.len() - 1)),
        KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => app.tl.list = Some(sel.saturating_sub(1)),
        KeyCode::Enter => {
            if run[sel].1 {
                enter(app, Some(run[sel].0));
            } else {
                app.toast = Some("Real stead would show the shell's output here".into());
            }
            app.tl.list = None;
        }
        KeyCode::Char('x') => app.tl.sim.stop_one(run[sel].0),
        KeyCode::Esc | KeyCode::Char('q') => app.tl.list = None,
        _ => return false,
    }
    true
}

fn enter(app: &mut App, id: Option<u32>) {
    let back = app.tl.scope;
    app.tl.scope = id;
    app.tl.hold.set(None);
    app.tl.fold_t.set(None);
    app.tl.sel = back.filter(|_| id.is_none()).map(Key::It);
    app.vm().focus = Focus::Timeline;
}

fn toggle(app: &mut App, k: Key) {
    if let Key::It(id) = k {
        match app.tl.sim.get(id).map(|i| i.k.clone()) {
            Some(K::Agent { .. }) => return enter(app, Some(id)),
            Some(K::User(_) | K::Say(_) | K::Notice(_)) | None => return,
            _ => {}
        }
    }
    flip(app, k);
}
fn flip(app: &mut App, k: Key) {
    keep(app, k);
    let shown = matches!(k, Key::It(id) if app.tl.set[THINKING] == 1 && app.tl.sim.get(id).is_some_and(|i| matches!(i.k, K::Think(_))));
    let o = app.tl.open.entry(k).or_insert(shown);
    *o = !*o;
}

pub fn click(app: &mut App, line: usize) {
    let k = app.tl.keys.borrow().get(line).copied().flatten();
    if let Some(k) = k {
        app.tl.sel = Some(k);
        toggle(app, k);
    }
}

pub fn scroll(app: &mut App, d: i32) {
    let (top, len, h) = {
        let c = app.conv.borrow();
        (c.top, c.cells.len(), usize::from(c.rect.height))
    };
    let max = len.saturating_sub(h);
    let to = (top as i32 - d).clamp(0, max as i32) as usize;
    app.tl.hold.set((to < max).then_some(to));
}

/// The blocks a cursor can stop on: (key, first line, last line).
fn blocks(app: &App) -> Vec<(Key, usize, usize)> {
    let mut out: Vec<(Key, usize, usize)> = vec![];
    for (n, k) in app.tl.keys.borrow().iter().enumerate() {
        match (k, out.last_mut()) {
            (Some(k), Some(l)) if l.0 == *k => l.2 = n,
            (Some(k), _) => out.push((*k, n, n)),
            _ => {}
        }
    }
    out
}

fn move_sel(app: &mut App, down: bool) {
    let b = blocks(app);
    if b.is_empty() {
        return;
    }
    let (top, h) = {
        let c = app.conv.borrow();
        (c.top, usize::from(c.rect.height))
    };
    let at = app.tl.sel.and_then(|s| b.iter().position(|x| x.0 == s));
    let Some(at) = at else {
        // nothing selected, or it folded away: the last block on screen
        app.tl.sel = b.iter().rfind(|x| x.1 < top + h).map(|x| x.0);
        return;
    };
    let cur = b[at];
    // a block taller than the page scrolls before the cursor leaves it
    if down && cur.2 >= top + h {
        return scroll(app, -3);
    }
    if !down && cur.1 < top {
        return scroll(app, 3);
    }
    let to = if down { (at + 1).min(b.len() - 1) } else { at.saturating_sub(1) };
    let n = b[to];
    app.tl.sel = Some(n.0);
    if down && to == at {
        app.tl.hold.set(None);
    } else if down && n.2 >= top + h {
        let by = (n.2 + 1 - top - h).min(n.1 - top);
        scroll(app, -(by as i32));
    } else if !down && n.1 < top {
        let by = (top - n.1).min((top + h).saturating_sub(n.2 + 1).max(3));
        scroll(app, by as i32);
    }
}

/// Keys with the conversation focused. False falls through to the app's own.
pub fn key(app: &mut App, k: KeyEvent) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if k.modifiers.contains(KeyModifiers::ALT) {
        return false;
    }
    let g = std::mem::take(&mut app.tl.pend_g);
    let half = i32::from(app.conv.borrow().rect.height) / 2;
    match (k.code, ctrl) {
        (KeyCode::Char('j') | KeyCode::Down, false) | (KeyCode::Char('n'), true) => move_sel(app, true),
        (KeyCode::Char('k') | KeyCode::Up, false) | (KeyCode::Char('p'), true) => move_sel(app, false),
        (KeyCode::Char('d'), true) => scroll(app, -half),
        (KeyCode::Char('u'), true) => scroll(app, half),
        (KeyCode::Char('g'), false) if g => {
            scroll(app, 100_000);
            app.tl.sel = blocks(app).first().map(|b| b.0);
        }
        (KeyCode::Char('g'), false) => app.tl.pend_g = true,
        (KeyCode::Char('G'), false) => {
            app.tl.hold.set(None);
            app.tl.sel = blocks(app).last().map(|b| b.0);
        }
        (KeyCode::Enter, false) => {
            if let Some(s) = app.tl.sel {
                toggle(app, s);
            }
        }
        (KeyCode::Char('o'), false) => {
            // on a Subagent it peeks; elsewhere it's Enter
            match app.tl.sel {
                Some(Key::It(id)) if app.tl.sim.get(id).is_some_and(|i| matches!(i.k, K::Agent { .. })) => flip(app, Key::It(id)),
                Some(s) => toggle(app, s),
                None => {}
            }
        }
        (KeyCode::Char('h') | KeyCode::Backspace, false) if app.tl.scope.is_some() => {
            let up = app.tl.scope.and_then(|s| app.tl.sim.get(s)).and_then(|i| i.parent);
            enter(app, up);
        }
        (KeyCode::Char('O'), false) => all_turns(app),
        (KeyCode::Char('/'), false) => app.tl.find = Some(String::new()),
        (KeyCode::Char('n'), false) => find(app, false),
        (KeyCode::Char('z'), false) => {
            // fold what the cursor is in: the nearest open header above it
            let b = blocks(app);
            if let Some(at) = app.tl.sel.and_then(|s| b.iter().position(|x| x.0 == s)) {
                if let Some(x) = b[..=at].iter().rfind(|x| app.tl.open.get(&x.0) == Some(&true)) {
                    app.tl.sel = Some(x.0);
                    flip(app, x.0);
                }
            }
        }
        (KeyCode::Char('+'), false) => app.tl.lines = (app.tl.lines + 1).min(20),
        (KeyCode::Char('-'), false) => app.tl.lines = (app.tl.lines - 1).max(1),
        (KeyCode::Char(']'), false) => skip(app, 5000.0),
        (KeyCode::Char('['), false) => skip(app, -5000.0),
        _ => return false,
    }
    if matches!(k.code, KeyCode::Char('+' | '-')) {
        app.toast = Some(format!("{} lines of live output", app.tl.lines));
    }
    true
}

// ---------------- the settings menu, find, and opening everything ----------------

pub fn settings(tl: &Tl) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&str, String)> = (0..6).map(|i| (NAMES[i], format!("\"{}\"", VALUES[i][tl.set[i]]))).collect();
    v.insert(3, ("output_lines", tl.lines.to_string()));
    v.push(("motion", format!("\"{}\"", MOTION[tl.motion])));
    v
}
pub fn preset(tl: &Tl) -> Option<usize> {
    PRESETS.iter().position(|p| p.1 == tl.set)
}
fn menu_step(tl: &mut Tl, row: usize, d: i32) {
    let step = |x: usize, n: usize| (x as i32 + d).rem_euclid(n as i32) as usize;
    match row {
        0 => tl.set = PRESETS[preset(tl).map_or(0, |p| step(p, PRESETS.len()))].1,
        1..=3 => tl.set[row - 1] = step(tl.set[row - 1], VALUES[row - 1].len()),
        4 => tl.lines = (tl.lines as i32 + d).clamp(1, 20) as usize,
        5..=7 => tl.set[row - 2] = step(tl.set[row - 2], VALUES[row - 2].len()),
        _ => tl.motion = step(tl.motion, 3),
    }
}
const ABOUT: [&str; 9] = [
    "sets the six keys marked • together; not saved as a key of its own",
    "collapse to one line once done, keep in full, or hide",
    "one line for a run of calls, one each, only running and failed ones, or none",
    "a running command's output: under it, in a panel, or not at all",
    "how much live output, and how much of a Subagent `o` shows",
    "one row each, a card while running, or only in the list above the composer",
    "what the agent writes between steps",
    "fold to “Worked for”, fold only the work, or leave everything open",
    "reduced drops the shimmer; off also stops the spinner and smooth text",
];
pub fn draw_menu(f: &mut Frame, area: Rect, app: &App) {
    let Some(sel) = app.tl.menu else { return };
    let tl = &app.tl;
    let w = area.width.min(66);
    let h = 14.min(area.height);
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let b = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(ACCENT)).title(" Conversation ".bold()).title_bottom(Line::from(" h l change · Esc close · saved to config.toml ".fg(DIM)));
    let inner = b.inner(r);
    f.render_widget(b, r);
    let mut rows = vec![("Preset", preset(tl).map_or("custom", |p| PRESETS[p].0).to_string())];
    rows.extend(settings(tl));
    for (i, (n, v)) in rows.iter().enumerate() {
        let on = i == sel;
        let used = matches!(i, 1..=3 | 5..=7);
        let idle = i == 4 && tl.set[OUTPUT] == 2;
        let mut l = Line::from(vec![if on { " ▌ ".fg(ACCENT) } else { "   ".into() }, format!("{}{n:<14}", if used { "• " } else { "  " }).into(), format!("‹ {} ›", v.trim_matches('"')).fg(if idle { DIM } else { ACCENT })]);
        if on {
            l = l.add_modifier(Modifier::BOLD);
        }
        let rr = Rect { y: inner.y + i as u16, height: 1, ..inner };
        if rr.y < inner.y + inner.height {
            f.render_widget(l, rr);
            hit(app, rr, Hit::ConvMenu(i));
        }
    }
    let about: Vec<L> = crate::ui::wrap(ABOUT[sel], usize::from(w) - 6).into_iter().map(|l| Line::from(format!("  {l}").fg(DIM))).collect();
    let ay = inner.y + 10;
    if ay < inner.y + inner.height {
        f.render_widget(Paragraph::new(about), Rect { y: ay, height: inner.y + inner.height - ay, ..inner });
    }
}
pub fn click_menu(app: &mut App, i: usize) {
    app.tl.menu = Some(i);
    menu_step(&mut app.tl, i, 1);
}
/// Keys while the menu or the find prompt is open, whatever has focus.
pub fn over_key(app: &mut App, k: KeyEvent) -> bool {
    if let Some(sel) = app.tl.menu {
        match k.code {
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => app.tl.menu = Some((sel + 1).min(8)),
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => app.tl.menu = Some(sel.saturating_sub(1)),
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => menu_step(&mut app.tl, sel, 1),
            KeyCode::Char('h') | KeyCode::Left => menu_step(&mut app.tl, sel, -1),
            KeyCode::Esc | KeyCode::Char('q') => app.tl.menu = None,
            _ => {}
        }
        return true;
    }
    if let Some(q) = &mut app.tl.find {
        match k.code {
            KeyCode::Char(c) => q.push(c),
            KeyCode::Backspace => {
                q.pop();
            }
            KeyCode::Enter => {
                app.tl.query = app.tl.find.take().unwrap_or_default().to_lowercase();
                find(app, true);
            }
            _ => app.tl.find = None,
        }
        return true;
    }
    false
}

/// Newest match first; opens whatever hides it.
fn find(app: &mut App, fresh: bool) {
    let q = app.tl.query.clone();
    if q.is_empty() {
        return;
    }
    let sim = &app.tl.sim;
    let main: Vec<&It> = sim.items.iter().filter(|i| i.parent.is_none() && i.s <= sim.t).collect();
    let has = |i: &&It| -> Option<bool> {
        let c = |s: &str| s.to_lowercase().contains(&q);
        match &i.k {
            K::User(u) => c(&crate::comp::text_of(u)).then_some(false),
            K::Say(s) | K::Notice(s) => c(s).then_some(false),
            K::Think(s) => c(s).then_some(true),
            K::Call { arg, out, .. } => if c(arg) { Some(false) } else { out.iter().any(|o| c(o)).then_some(true) },
            K::Agent { name, result, .. } => (c(name) || c(result)).then_some(false),
        }
    };
    let hits: Vec<(usize, bool)> = main.iter().enumerate().filter_map(|(n, i)| has(i).map(|x| (n, x))).collect();
    if hits.is_empty() {
        app.toast = Some(format!("No match for “{q}”"));
        return;
    }
    app.tl.at = if fresh { hits.len() - 1 } else { (app.tl.at + hits.len() - 1) % hits.len() };
    let (n, inner) = hits[app.tl.at];
    let id = main[n].id;
    let mut open = vec![];
    let from = main[..=n].iter().rposition(|i| matches!(i.k, K::User(_))).unwrap_or(0);
    let last = main.get(n + 1).is_none_or(|i| matches!(i.k, K::User(_)));
    if from < n && !(last && matches!(main[n].k, K::Say(_))) {
        open.push(Key::Work(main[from + 1].id));
    }
    if matches!(main[n].k, K::Call { .. }) {
        let g = main[..n].iter().rposition(|i| !matches!(i.k, K::Call { .. })).map_or(0, |x| x + 1);
        open.push(Key::Group(main[g].id));
    }
    if inner {
        open.push(Key::It(id));
    }
    app.toast = Some(format!("“{q}” {} of {} · n older", hits.len() - app.tl.at, hits.len()));
    for k in open {
        app.tl.open.insert(k, true);
    }
    app.tl.sel = Some(Key::It(id));
    app.tl.anchor.set(Some((Key::It(id), usize::from(app.conv.borrow().rect.height) / 3)));
}

/// `O`: open every finished Turn, or fold them all when they're open.
fn all_turns(app: &mut App) {
    let ks: Vec<Key> = app.tl.keys.borrow().iter().flatten().filter(|k| matches!(k, Key::Work(_))).copied().collect();
    let to = ks.iter().any(|k| app.tl.open.get(k) != Some(&true));
    if let Some(s) = app.tl.sel.or(ks.last().copied()) {
        keep(app, s);
    }
    for k in ks {
        app.tl.open.insert(k, to);
    }
    app.toast = Some(if to { "Every finished Turn is open · O folds them" } else { "Every finished Turn is folded" }.into());
}
fn keep(app: &App, k: Key) {
    let top = app.conv.borrow().top;
    if let Some(l) = app.tl.keys.borrow().iter().position(|x| *x == Some(k)).filter(|l| *l >= top) {
        app.tl.anchor.set(Some((k, l - top)));
    }
}

/// `--bench`: what each motion setting costs to redraw, in bytes written to the terminal.
pub fn bench(app: &mut App) {
    use std::io::Write;
    struct W(std::rc::Rc<Cell<usize>>);
    impl Write for W {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.set(self.0.get() + b.len());
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    println!("{:<14} {:<9} {:<8} {:>6} {:>9} {:>9} {:>8}", "scene", "size", "motion", "secs", "avg kB/s", "peak kB/s", "frames/s");
    for (scene, size, pre) in [(0, (120, 40), 0), (0, (80, 24), 0), (0, (120, 40), 1), (0, (120, 40), 2), (1, (120, 40), 0), (2, (120, 40), 0)] {
        for motion in 0..3 {
            app.tl.scene = scene;
            app.tl.set = PRESETS[pre].1;
            app.tl.motion = motion;
            load(app);
            let n = std::rc::Rc::new(Cell::new(0));
            let mut term = ratatui::Terminal::with_options(ratatui::backend::CrosstermBackend::new(W(n.clone())), ratatui::TerminalOptions { viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, size.0, size.1)) }).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            n.set(0);
            let (mut frames, mut peak, mut sec, mut from) = (0, 0, 0.0, 0);
            let mut last = String::new();
            while app.tl.sim.t < app.tl.sim.end {
                let ms = frame_ms(&app.tl);
                tick(app, ms);
                term.draw(|f| crate::ui::draw(f, app)).unwrap();
                frames += 1;
                sec += ms;
                if sec >= 1000.0 {
                    peak = peak.max(n.get() - from);
                    from = n.get();
                    sec = 0.0;
                }
                last = PRESETS[pre].0.into();
            }
            let s = app.tl.sim.t / 1e3;
            println!("{:<14} {:<9} {:<8} {:>6.0} {:>9.1} {:>9.1} {:>8.1}  {last}", SCENES[scene], format!("{}x{}", size.0, size.1), MOTION[motion], s, n.get() as f64 / s / 1e3, peak as f64 / 1e3, frames as f64 / s);
        }
    }
}
