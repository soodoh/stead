//! PROTOTYPE composer keys (soodoh/stead#444). Runs before the keymap while the composer has
//! focus; whatever it returns `false` for falls through to the global and view layers.
//! These keys are hardcoded here, so `keys.toml` doesn't remap them in this prototype.

use crate::comp::*;
use crate::data::Status;
use crate::{App, Focus, Obj};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

type Mods = KeyModifiers;

fn class(c: &Cell) -> u8 {
    match c {
        Cell::Chip(..) => 3,
        Cell::Ch(c) if c.is_whitespace() => 0,
        Cell::Ch(c) if c.is_alphanumeric() || *c == '_' => 1,
        _ => 2,
    }
}
fn word_fwd(c: &[Cell], mut i: usize) -> usize {
    if i < c.len() {
        let k = class(&c[i]);
        i += 1;
        while i < c.len() && class(&c[i]) == k && k != 3 {
            i += 1;
        }
    }
    while i < c.len() && class(&c[i]) == 0 {
        i += 1;
    }
    i
}
fn word_back(c: &[Cell], mut i: usize) -> usize {
    while i > 0 && class(&c[i - 1]) == 0 {
        i -= 1;
    }
    if i > 0 {
        let k = class(&c[i - 1]);
        i -= 1;
        while i > 0 && class(&c[i - 1]) == k && k != 3 {
            i -= 1;
        }
    }
    i
}
fn word_end(c: &[Cell], i: usize) -> usize {
    let mut j = i + 1;
    while j < c.len() && class(&c[j]) == 0 {
        j += 1;
    }
    while j + 1 < c.len() && class(&c[j]) != 3 && class(&c[j + 1]) == class(&c[j]) {
        j += 1;
    }
    j
}

impl App {
    /// The Thread whose composer takes keys.
    pub fn comp_id(&self) -> Option<usize> {
        if let Obj::Thread(i) = self.v().obj { Some(i) } else { None }
    }

    /// F2-F4 and F6-F9: the prototype's own switches.
    pub fn proto_key(&mut self, n: u8) -> bool {
        let v = &mut self.pvars;
        let next = |x: &mut usize, len: usize| *x = (*x + 1) % len;
        match n {
            2 => next(&mut v.pop, POPS.len()),
            3 => next(&mut v.strip, STRIPS.len()),
            4 => next(&mut v.chip, CHIPS.len()),
            6 => next(&mut v.scene, SCENES.len()),
            7 => next(&mut v.size, SIZES.len()),
            9 => next(&mut v.harness, HARNESSES.len()),
            8 => {
                self.with_comp(|a, c| a.step(c));
                return true;
            }
            _ => return false,
        }
        if n == 6 || n == 9 {
            self.scene();
        }
        self.toast = None;
        true
    }

    pub fn scene(&mut self) {
        self.open(Obj::Thread(1));
        self.inbox.retain(|n| n.id != 1);
        let mut c = Comp::default();
        c.load_scene(self.pvars.scene, &HARNESSES[self.pvars.harness]);
        self.comps.insert(1, c);
        self.vm().focus = Focus::Composer;
        self.vm().normal = false;
        self.with_comp(|_, _| ());
    }

    pub fn with_comp<R: Default>(&mut self, f: impl FnOnce(&mut App, &mut Comp) -> R) -> R {
        let Some(id) = self.comp_id() else { return R::default() };
        let mut c = self.comps.remove(&id).unwrap_or_default();
        let r = f(self, &mut c);
        let st = if c.limited { Status::Limited } else if c.question { Status::NeedsYou } else if c.working { Status::Working } else { Status::Idle };
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == id) {
            t.status = st;
        }
        self.comps.insert(id, c);
        r
    }

    fn say(&mut self, s: impl Into<String>) {
        self.toast = Some(s.into());
    }

    /// F8: what the agent would do next.
    fn step(&mut self, c: &mut Comp) {
        let h = &HARNESSES[self.pvars.harness];
        let editing = c.edit.as_ref().map(|e| e.at);
        if let Some(i) = (0..c.pend.len()).find(|i| c.pend[*i].state == PState::Sent && editing != Some(*i)) {
            let p = c.pend.remove(i);
            c.log.push(p.cells);
            if let Some(e) = c.edit.as_mut().filter(|e| e.at > i) {
                e.at -= 1;
            }
            self.say(if h.says_read { format!("{} read your message: it moved into the conversation", h.name) } else { format!("{} replied, so Stead guesses it read your message", h.name) });
        } else if c.question {
            self.say("The agent waits for your answer");
        } else if c.working && !c.pend.is_empty() && editing != Some(0) {
            let p = c.pend.remove(0);
            c.log.push(p.cells);
            if let Some(e) = &mut c.edit {
                e.at -= 1;
            }
            self.say("Turn ended · the oldest queued message started the next one");
        } else if c.working {
            c.working = false;
            c.suggestion = (h.name == "Claude").then_some("commit this and open a pull request");
            self.say("Turn ended");
        } else {
            self.say("Nothing is running");
        }
        c.psel = None;
    }

    pub fn comp_key(&mut self, k: KeyEvent) -> bool {
        self.with_comp(|a, c| a.comp_key_in(c, k))
    }

    fn comp_key_in(&mut self, c: &mut Comp, k: KeyEvent) -> bool {
        let (ctrl, alt) = (k.modifiers.contains(Mods::CONTROL), k.modifiers.contains(Mods::ALT));
        if c.psel.is_some() {
            return self.strip_key(c, k);
        }
        if self.v().focus != Focus::Composer {
            return false;
        }
        let normal = self.v().normal;
        // 1. an open popover wins
        if let Some(p) = c.popover(normal) {
            let n = p.items.len();
            c.sel = c.sel.min(n - 1);
            match (k.code, ctrl, alt) {
                (KeyCode::Down | KeyCode::Tab, false, false) | (KeyCode::Char('n'), true, false) => c.sel = (c.sel + 1) % n,
                (KeyCode::Up | KeyCode::BackTab, false, false) | (KeyCode::Char('p'), true, false) => c.sel = (c.sel + n - 1) % n,
                (KeyCode::Enter, false, false) if !k.modifiers.contains(Mods::SHIFT) => c.accept(&p, c.sel),
                (KeyCode::Esc, ..) | (KeyCode::Char('g'), true, _) => c.closed = Some(p.start),
                _ => return self.text_key(c, k, normal),
            }
            return true;
        }
        // 2. a suggestion, in an empty composer
        if c.cells.is_empty() && c.suggestion.is_some() && c.edit.is_none() {
            match (k.code, ctrl, alt) {
                (KeyCode::Tab | KeyCode::Right, false, false) => {
                    c.save();
                    c.set(parse(c.suggestion.unwrap()));
                    self.vm().normal = false;
                    return true;
                }
                (KeyCode::Esc, ..) | (KeyCode::Char('g'), true, _) => {
                    c.suggestion = None;
                    return true;
                }
                _ => {}
            }
        }
        self.text_key(c, k, normal)
    }

    fn text_key(&mut self, c: &mut Comp, k: KeyEvent, normal: bool) -> bool {
        let used = if normal { self.normal_key(c, k) } else { self.insert_key(c, k) };
        let max = if self.v().normal { c.line_max() } else { c.cells.len() };
        c.cur = c.cur.min(max);
        if used && c.closed.is_some_and(|s| c.cur <= s || !matches!(c.cells.get(s), Some(Cell::Ch('/' | '$' | '@'))) && s != 2) {
            c.closed = None;
        }
        used
    }

    fn insert_key(&mut self, c: &mut Comp, k: KeyEvent) -> bool {
        let (ctrl, alt, shift) = (k.modifiers.contains(Mods::CONTROL), k.modifiers.contains(Mods::ALT), k.modifiers.contains(Mods::SHIFT));
        let vim = self.vim();
        let n = c.cells.len();
        let (ls, le) = c.line(c.cur.min(n));
        match (k.code, ctrl, alt) {
            (KeyCode::Char(ch @ '1'..='3'), false, false) if c.question && n == 0 => {
                c.question = false;
                self.say(format!("Answered with option {ch}"));
            }
            (KeyCode::Char(ch), false, false) => {
                if ch == ' ' || c.undo.is_empty() {
                    c.save();
                }
                if ch == ' ' {
                    c.chipify();
                }
                c.insert(&ch.to_string());
                c.sel = 0;
            }
            (KeyCode::Enter, false, false) if !shift => self.comp_send(c, false),
            (KeyCode::Enter, false, false) | (KeyCode::Char('j'), true, false) => c.newline(),
            (KeyCode::Backspace, ..) if alt || ctrl => {
                c.save();
                let s = word_back(&c.cells, c.cur);
                c.cells.drain(s..c.cur);
                c.cur = s;
            }
            (KeyCode::Backspace, ..) => {
                if c.cur > 0 {
                    c.save();
                    c.cur -= 1;
                    c.cells.remove(c.cur);
                    c.sel = 0;
                }
            }
            (KeyCode::Tab, false, false) => {
                if c.closed.is_some() {
                    c.closed = None;
                } else if marker(&flat(&c.cells[ls..le]).iter().collect::<String>()).is_some() && !c.in_code(c.cur) {
                    c.save();
                    c.cells.splice(ls..ls, [Cell::Ch(' '), Cell::Ch(' ')]);
                    c.cur += 2;
                } else if c.in_code(c.cur) {
                    c.insert("  ");
                }
            }
            (KeyCode::Char('v'), true, false) => {
                c.save();
                c.images += 1;
                c.cells.splice(c.cur..c.cur, [Cell::Chip(Kind::Image, format!("[Image {}]", c.images)), Cell::Ch(' ')]);
                c.cur += 2;
                self.say("Pasted a pretend image");
            }
            (KeyCode::Left, false, false) => c.cur = c.cur.saturating_sub(1),
            (KeyCode::Right, false, false) => c.cur += 1,
            (KeyCode::Left, true, _) => c.cur = word_back(&c.cells, c.cur),
            (KeyCode::Right, true, _) => c.cur = word_fwd(&c.cells, c.cur),
            (KeyCode::Home, ..) => c.cur = ls,
            (KeyCode::End, ..) => c.cur = le,
            (KeyCode::Up, false, false) => self.vertical(c, false),
            (KeyCode::Down, false, false) => self.vertical(c, true),
            (KeyCode::Char('w'), true, false) => {
                c.save();
                let s = word_back(&c.cells, c.cur);
                c.cells.drain(s..c.cur);
                c.cur = s;
            }
            (KeyCode::Char('u'), true, false) => {
                c.save();
                c.cells.drain(ls..c.cur);
                c.cur = ls;
            }
            (KeyCode::Delete, ..) if c.cur < n => {
                c.save();
                c.cells.remove(c.cur);
            }
            (KeyCode::Esc, ..) if vim => {
                self.vm().normal = true;
                if c.cur > ls {
                    c.cur -= 1;
                }
            }
            (KeyCode::Char('c'), true, false) if vim => {
                self.vm().normal = true;
                if c.cur > ls {
                    c.cur -= 1;
                }
            }
            (KeyCode::Char('d'), true, false) if n > 0 => {
                if c.cur < n {
                    c.save();
                    c.cells.remove(c.cur);
                }
            }
            // emacs
            (KeyCode::Char(x), true, false) if !vim => match x {
                'a' => c.cur = ls,
                'e' => c.cur = le,
                'b' => c.cur = c.cur.saturating_sub(1),
                'f' => c.cur += 1,
                'n' => self.vertical(c, true),
                'p' => self.vertical(c, false),
                'k' => {
                    c.save();
                    let e = if le == c.cur && le < n { le + 1 } else { le };
                    c.yank = c.cells.drain(c.cur..e).collect();
                }
                'y' => {
                    c.save();
                    let y = c.yank.clone();
                    let m = y.len();
                    c.cells.splice(c.cur..c.cur, y);
                    c.cur += m;
                }
                '_' | '/' | '7' => c.undo(),
                _ => return false,
            },
            (KeyCode::Char(x @ ('b' | 'f' | 'd')), false, true) if !vim => match x {
                'b' => c.cur = word_back(&c.cells, c.cur),
                'f' => c.cur = word_fwd(&c.cells, c.cur),
                _ => {
                    c.save();
                    let e = word_fwd(&c.cells, c.cur);
                    c.cells.drain(c.cur..e);
                }
            },
            _ => return false,
        }
        true
    }

    /// Up and down by drawn row; past the first or last row, sent messages.
    fn vertical(&mut self, c: &mut Comp, down: bool) {
        let w = usize::from(c.width.get().max(10));
        let st = self.pvars.chip;
        let rs = rows(&c.cells, w, st);
        let at = row_of(&rs, c.cur);
        let width = |a: usize, b: usize| c.cells[a..b].iter().map(|x| cell_text(x, st, w).chars().count()).sum::<usize>();
        let col = rs[at].indent + width(rs[at].start, c.cur);
        let to = if down { at + 1 } else { at.wrapping_sub(1) };
        let Some(r) = rs.get(to) else {
            return c.recall(!down);
        };
        let mut i = r.start;
        while i < r.end && r.indent + width(r.start, i + 1) <= col {
            i += 1;
        }
        c.cur = if i == r.end && !r.hard { r.end - 1 } else { i };
    }

    fn normal_key(&mut self, c: &mut Comp, k: KeyEvent) -> bool {
        let (ctrl, alt) = (k.modifiers.contains(Mods::CONTROL), k.modifiers.contains(Mods::ALT));
        if alt {
            return false;
        }
        let n = c.cells.len();
        let (ls, le) = c.line(c.cur.min(n));
        if ctrl {
            match k.code {
                KeyCode::Char('r') => {
                    if let Some((t, u)) = c.redo.pop() {
                        c.undo.push((std::mem::replace(&mut c.cells, t), c.cur));
                        c.cur = u;
                    }
                }
                KeyCode::Char('c') => {
                    if n > 0 {
                        c.save();
                        c.log_draft();
                        self.say("Cleared · u brings it back");
                    } else if c.working {
                        c.working = false;
                        self.say("Stopped the Turn · queued messages wait");
                    } else {
                        self.arm_quit("Ctrl-C");
                    }
                }
                _ => return false,
            }
            return true;
        }
        if let Some(op) = c.op.take() {
            let r = match k.code {
                KeyCode::Char(x) if x == op => Some((ls, le, true)),
                KeyCode::Char('w') if op == 'c' => {
                    let e = word_end(&c.cells, c.cur) + 1;
                    let e = if c.cells.get(c.cur).is_some_and(|x| class(x) == 3) || c.cur + 1 >= n || class(&c.cells[c.cur]) != class(&c.cells[c.cur + 1]) { c.cur + 1 } else { e };
                    Some((c.cur, e.min(le), false))
                }
                KeyCode::Char('w') => Some((c.cur, word_fwd(&c.cells, c.cur).min(le), false)),
                KeyCode::Char('e') => Some((c.cur, (word_end(&c.cells, c.cur) + 1).min(le), false)),
                KeyCode::Char('b') => Some((word_back(&c.cells, c.cur), c.cur, false)),
                KeyCode::Char('0') => Some((ls, c.cur, false)),
                KeyCode::Char('$') => Some((c.cur, le, false)),
                _ => None,
            };
            if let Some((s, mut e, lines)) = r.filter(|(s, e, l)| *l || e > s) {
                c.save();
                let mut s = s;
                c.yank = c.cells[s..e].to_vec();
                if lines {
                    c.yank.push(Cell::Ch('\n'));
                }
                if op == 'y' {
                    return true;
                }
                if lines && op == 'd' {
                    if e < n {
                        e += 1;
                    } else if s > 0 {
                        s -= 1;
                    }
                }
                c.cells.drain(s..e);
                c.cur = if lines && op == 'd' { c.line(s.min(c.cells.len())).0 } else { s };
                if op == 'c' {
                    self.vm().normal = false;
                }
            }
            return true;
        }
        let insert = |a: &mut App| a.vm().normal = false;
        match k.code {
            KeyCode::Char('h') | KeyCode::Left => c.cur = c.cur.saturating_sub(1).max(ls),
            KeyCode::Char('l') | KeyCode::Right => c.cur = (c.cur + 1).min(le.saturating_sub(1)).max(ls),
            KeyCode::Char('w') => c.cur = word_fwd(&c.cells, c.cur),
            KeyCode::Char('b') => c.cur = word_back(&c.cells, c.cur),
            KeyCode::Char('e') => c.cur = word_end(&c.cells, c.cur),
            KeyCode::Char('0') | KeyCode::Home => c.cur = ls,
            KeyCode::Char('^') => c.cur = ls + c.cells[ls..le].iter().take_while(|x| x.is_space()).count(),
            KeyCode::Char('$') | KeyCode::End => c.cur = le.saturating_sub(1).max(ls),
            KeyCode::Char('G') => c.cur = n,
            KeyCode::Char('g') => c.cur = 0,
            KeyCode::Char('k') | KeyCode::Up => self.vertical(c, false),
            KeyCode::Char('j') | KeyCode::Down => self.vertical(c, true),
            KeyCode::Char('x') | KeyCode::Delete => {
                if c.cur < le {
                    c.save();
                    c.yank = vec![c.cells.remove(c.cur)];
                    c.cur = c.cur.min((le - 1).saturating_sub(1)).max(ls);
                }
            }
            KeyCode::Char('D' | 'C') => {
                c.save();
                c.yank = c.cells.drain(c.cur..le.max(c.cur)).collect();
                if k.code == KeyCode::Char('C') {
                    insert(self);
                } else {
                    c.cur = c.cur.saturating_sub(1).max(ls);
                }
            }
            KeyCode::Char(o @ ('d' | 'c' | 'y')) => c.op = Some(o),
            KeyCode::Char('p' | 'P') => {
                c.save();
                let y = c.yank.clone();
                let lines = y.last().is_some_and(Cell::is_nl);
                let after = k.code == KeyCode::Char('p');
                let mut at = if lines { if after { (le + 1).min(n) } else { ls } } else { (c.cur + usize::from(after)).min(le) };
                if lines && after && le == n {
                    c.cells.push(Cell::Ch('\n'));
                    at = n + 1;
                }
                let m = y.len();
                c.cells.splice(at..at, y);
                c.cur = if lines { at } else { (at + m).saturating_sub(1) };
            }
            KeyCode::Char('u') => c.undo(),
            KeyCode::Char('i') => insert(self),
            KeyCode::Char('a') => {
                insert(self);
                c.cur = (c.cur + 1).min(le);
            }
            KeyCode::Char('I') => {
                insert(self);
                c.cur = ls;
            }
            KeyCode::Char('A') => {
                insert(self);
                c.cur = le;
            }
            KeyCode::Char('o') => {
                insert(self);
                c.cur = le;
                c.newline();
            }
            KeyCode::Char('O') => {
                insert(self);
                c.save();
                c.cur = ls;
                c.insert("\n");
                c.cur = ls;
            }
            KeyCode::Char('Q') if !c.pend.is_empty() => c.psel = Some(c.pend.len() - 1),
            KeyCode::Enter => self.comp_send(c, false),
            // the leader, Esc to the conversation, Shift-Tab, F-keys
            KeyCode::Char(' ') | KeyCode::Esc | KeyCode::BackTab | KeyCode::F(_) => return false,
            _ => {}
        }
        true
    }

    // ---------- pending messages ----------

    fn strip_key(&mut self, c: &mut Comp, k: KeyEvent) -> bool {
        let n = c.pend.len();
        let i = c.psel.unwrap_or(0).min(n.saturating_sub(1));
        let (ctrl, alt) = (k.modifiers.contains(Mods::CONTROL), k.modifiers.contains(Mods::ALT));
        if n == 0 {
            c.psel = None;
            return false;
        }
        let queued = |c: &Comp, i: usize| c.pend.get(i).is_some_and(|p| p.state == PState::Queued);
        match (k.code, ctrl, alt) {
            (KeyCode::Char('k') | KeyCode::Up, false, false) | (KeyCode::Char('p'), true, false) => c.psel = Some(i.saturating_sub(1)),
            (KeyCode::Char('j') | KeyCode::Down, false, false) | (KeyCode::Char('n'), true, false) => c.psel = (i + 1 < n).then_some(i + 1),
            (KeyCode::Char('K'), false, false) if i > 0 && queued(c, i) && queued(c, i - 1) => {
                c.pend.swap(i, i - 1);
                c.psel = Some(i - 1);
            }
            (KeyCode::Char('J'), false, false) if queued(c, i) && queued(c, i + 1) => {
                c.pend.swap(i, i + 1);
                c.psel = Some(i + 1);
            }
            (KeyCode::Char('K' | 'J'), false, false) => self.say("Only queued messages can be reordered"),
            (KeyCode::Char('e') | KeyCode::Enter, false, false) => {
                if self.can_take(c, i) {
                    c.psel = None;
                    self.start_edit(c, i);
                }
            }
            (KeyCode::Char('d' | 'x'), false, false) => {
                if self.can_take(c, i) {
                    c.pend.remove(i);
                    c.psel = (n > 1).then(|| i.min(n - 2));
                    self.say("Cancelled");
                }
            }
            (KeyCode::Char('!'), false, false) => {
                c.psel = None;
                self.send_now(c, i);
            }
            (KeyCode::Esc, ..) | (KeyCode::Char('g'), true, false) => c.psel = None,
            (KeyCode::Char('i'), false, false) => c.psel = None,
            (KeyCode::Char(_), false, false) => {}
            _ => return false,
        }
        if c.psel.is_none() {
            let v = self.vm();
            v.focus = Focus::Composer;
            v.normal = false;
        }
        true
    }

    fn can_take(&mut self, c: &Comp, i: usize) -> bool {
        let h = &HARNESSES[self.pvars.harness];
        let ok = c.pend[i].state == PState::Queued || h.withdraw;
        if !ok {
            self.say(format!("{} can't take back a sent message · ! interrupts and sends it", h.name));
        }
        ok
    }

    fn start_edit(&mut self, c: &mut Comp, i: usize) {
        if c.edit.is_none() {
            c.edit = Some(Edit { at: i, draft: std::mem::take(&mut c.cells) });
        }
        c.edit.as_mut().unwrap().at = i;
        c.set(c.pend[i].cells.clone());
        let v = self.vm();
        v.focus = Focus::Composer;
        v.normal = false;
        self.say(if c.pend[i].state == PState::Sent { "Took it back from the agent · Enter sends it again" } else { "Editing a queued message · Enter keeps its place" });
    }

    fn finish_edit(&mut self, c: &mut Comp) {
        if let Some(e) = c.edit.take() {
            let now = std::mem::take(&mut c.cells);
            if now.is_empty() {
                c.pend.remove(e.at);
                self.say("Cancelled that message");
            } else {
                c.pend[e.at].cells = now;
                self.say(if c.pend[e.at].state == PState::Sent { "Sent again" } else { "Saved" });
            }
            c.set(e.draft);
        }
    }

    /// A-Up / A-Down (prefix u / U): walk the pending messages, newest first.
    pub fn edit_pending(&mut self, older: bool) {
        self.with_comp(|a, c| {
            let withdraw = HARNESSES[a.pvars.harness].withdraw;
            let ok = |i: &usize| c.pend[*i].state == PState::Queued || withdraw;
            let from = c.edit.as_ref().map_or(c.pend.len(), |e| e.at);
            let to = if older { (0..from).rev().find(ok) } else { (from + 1..c.pend.len()).find(ok) };
            match to {
                Some(i) => {
                    if let Some(e) = &c.edit {
                        c.pend[e.at].cells = std::mem::take(&mut c.cells);
                    }
                    a.start_edit(c, i);
                }
                None if !older => a.finish_edit(c),
                None if c.pend.is_empty() => a.say("Nothing is pending"),
                None if c.edit.is_some() => a.say("That's the oldest one you can edit"),
                None => {
                    a.can_take(c, 0);
                }
            }
        });
    }

    fn send_now(&mut self, c: &mut Comp, i: usize) {
        let h = &HARNESSES[self.pvars.harness];
        let p = c.pend.remove(i);
        if p.state == PState::Queued && h.steer && c.working && !c.question {
            let at = c.pend.iter().take_while(|p| p.state == PState::Sent).count();
            c.pend.insert(at, Pend { state: PState::Sent, ..p });
            self.say("Sent now, into the running Turn");
        } else {
            c.log.push(p.cells);
            c.working = true;
            c.question = false;
            self.say("Interrupted the Turn and sent it");
        }
    }

    /// A-Enter (C-Enter, prefix q).
    pub fn send_other(&mut self) {
        self.with_comp(|a, c| {
            if !c.cells.is_empty() {
                return a.comp_send(c, true);
            }
            match c.pend.iter().position(|p| p.state == PState::Queued) {
                Some(i) => a.send_now(c, i),
                None => a.say("Nothing is queued"),
            }
        });
    }

    fn comp_send(&mut self, c: &mut Comp, other: bool) {
        if c.edit.is_some() {
            return self.finish_edit(c);
        }
        c.chipify();
        while c.cells.last().is_some_and(Cell::is_space) {
            c.cells.pop();
        }
        if c.cells.is_empty() {
            c.cur = 0;
            return;
        }
        let m = std::mem::take(&mut c.cells);
        c.set(vec![]);
        c.undo.clear();
        self.vm().normal = false;
        let h = &HARNESSES[self.pvars.harness];
        if c.question && !other {
            c.question = false;
            c.log.push(m);
            return self.say("Answered in your own words");
        }
        if let Some(Cell::Chip(Kind::Command, cmd)) = m.first().cloned() {
            if let "/clear" | "/model" | "/fork" = cmd.as_str() {
                return self.say(match cmd.as_str() {
                    "/clear" => "Fresh session".into(),
                    "/fork" => "Forked from the last completed reply".into(),
                    _ => format!("Model:{}", text_of(&m[1..])),
                });
            }
            if c.working {
                c.pend.push(Pend { cells: m, state: PState::Queued });
                return self.say(format!("{cmd} waits for the Turn to end"));
            }
        }
        if !c.working {
            c.log.push(m);
            c.working = true;
            c.limited = false;
            c.suggestion = None;
            return;
        }
        if other && !h.steer {
            c.log.push(m);
            return self.say(format!("{} can't steer, so this interrupted the Turn and sent", h.name));
        }
        if h.steer && !other {
            let at = c.pend.iter().take_while(|p| p.state == PState::Sent).count();
            c.pend.insert(at, Pend { cells: m, state: PState::Sent });
        } else {
            c.pend.push(Pend { cells: m, state: PState::Queued });
        }
    }

    pub fn comp_paste(&mut self, s: &str) {
        self.with_comp(|_, c| {
            c.save();
            let p = parse(&s.replace("\r\n", "\n").replace('\r', "\n"));
            let n = p.len();
            c.cells.splice(c.cur..c.cur, p);
            c.cur += n;
        });
    }

    pub fn comp_click(&mut self, x: u16, y: u16) {
        let st = self.pvars.chip;
        self.with_comp(|_, c| {
            let g = c.geom.get();
            let rs = rows(&c.cells, usize::from(g.text.width).saturating_sub(1), st);
            let Some(r) = rs.get(g.first + usize::from(y.saturating_sub(g.text.y))) else { return };
            let mut w = r.indent;
            c.cur = r.start;
            for i in r.start..r.end {
                w += cell_text(&c.cells[i], st, 60).chars().count();
                if w > usize::from(x.saturating_sub(g.text.x)) {
                    break;
                }
                c.cur = i + 1;
            }
        });
    }

    pub fn comp_click_item(&mut self, i: usize) {
        self.with_comp(|_, c| {
            if let Some(p) = c.popover(false) {
                c.accept(&p, i);
            }
        });
    }
    pub fn comp_click_pending(&mut self, i: usize) {
        self.with_comp(|_, c| c.psel = Some(i));
    }
}

impl Comp {
    fn undo(&mut self) {
        while let Some((t, u)) = self.undo.pop() {
            if t != self.cells {
                self.redo.push((std::mem::replace(&mut self.cells, t), self.cur));
                self.cur = u;
                return;
            }
        }
    }
    fn log_draft(&mut self) {
        self.cells.clear();
        self.cur = 0;
    }
    /// In NORMAL the cursor sits on a cell, never past the last one.
    fn line_max(&self) -> usize {
        let n = self.cells.len();
        if n > 0 && self.cells[n - 1].is_nl() { n } else { n.saturating_sub(1) }
    }
}
