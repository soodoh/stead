//! PROTOTYPE — copy mode, selection and scrolling for the Conversation pane (soodoh/stead#52
//! round 12), the same as a Terminal's: `C-Space [` (or the wheel) enters it, the keys are the
//! terminal copy mode's, a mouse drag selects and copies, and the status bar reads the same.
//! It works on the conversation as drawn (rendered off-screen each frame), so what you select
//! is exactly what you see.

use crate::App;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

pub struct Cc {
    pub line: usize,
    pub col: usize,
    pub anchor: Option<(usize, usize)>,
    pub linewise: bool,
    /// Entered with the wheel: just scrolling; scrolling back to the bottom leaves.
    pub passive: bool,
    pub search: String,
    pub editing: Option<String>,
    pub pending_g: bool,
}

/// The conversation as last drawn: its rect, every row's cells, and the first visible row.
#[derive(Default)]
pub struct Cache {
    pub rect: Rect,
    pub cells: Vec<Vec<String>>,
    pub top: usize,
}

impl Cache {
    fn row_text(&self, r: usize, from: usize, to: usize) -> String {
        self.cells.get(r).map(|c| c[from.min(c.len())..to.min(c.len())].concat()).unwrap_or_default()
    }
    fn width(&self) -> usize {
        self.rect.width as usize
    }
}

/// Render the timeline off-screen so copy mode sees exactly what's drawn.
pub fn cache(app: &App, log: Rect, lines: &[Line<'static>], top: usize) {
    let total = lines.len().max(1) as u16;
    let mut buf = Buffer::empty(Rect::new(0, 0, log.width, total));
    Paragraph::new(lines.to_vec()).render(buf.area, &mut buf);
    let cells = (0..total).map(|y| (0..log.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
    *app.conv.borrow_mut() = Cache { rect: log, cells, top };
}

fn order(a: (usize, usize), b: (usize, usize)) -> ((usize, usize), (usize, usize)) {
    if a <= b { (a, b) } else { (b, a) }
}

fn selected_text(c: &Cache, a: (usize, usize), b: (usize, usize), linewise: bool) -> String {
    let (s, e) = order(a, b);
    let mut out = vec![];
    for r in s.0..=e.0 {
        let (from, to) = if linewise { (0, c.width()) } else { (if r == s.0 { s.1 } else { 0 }, if r == e.0 { e.1 + 1 } else { c.width() }) };
        out.push(c.row_text(r, from, to).trim_end().to_string());
    }
    out.join("\n").trim_matches('\n').to_string()
}

/// Draw the selection, cursor and status bar over the conversation.
pub fn overlay(f: &mut Frame, app: &App) {
    let c = app.conv.borrow();
    let r = c.rect;
    let sel = match (&*app.cc.borrow(), app.cdrag.get()) {
        (_, Some((a, b))) => Some((a, b, false)),
        (Some(cc), _) => cc.anchor.map(|a| (a, (cc.line, cc.col), cc.linewise)),
        _ => None,
    };
    if let Some((a, b, linewise)) = sel {
        let (s, e) = order(a, b);
        for row in s.0.max(c.top)..=e.0.min(c.top + r.height as usize - 1) {
            let (from, to) = if linewise { (0, c.width()) } else { (if row == s.0 { s.1 } else { 0 }, if row == e.0 { e.1 + 1 } else { c.width() }) };
            for x in from..to.min(c.width()) {
                let cell = &mut f.buffer_mut()[(r.x + x as u16, r.y + (row - c.top) as u16)];
                cell.set_style(Style::new().bg(Color::LightBlue).fg(Color::Black));
            }
        }
    }
    let cc = app.cc.borrow();
    let Some(cc) = cc.as_ref() else { return };
    if !cc.passive && cc.line >= c.top && cc.line < c.top + r.height as usize {
        let cell = &mut f.buffer_mut()[(r.x + cc.col.min(c.width().saturating_sub(1)) as u16, r.y + (cc.line - c.top) as u16)];
        cell.set_style(Style::new().bg(Color::White).fg(Color::Black));
    }
    let up = c.cells.len().saturating_sub(c.top + r.height as usize);
    let msg = if let Some(q) = &cc.editing {
        format!(" /{q}▏ ")
    } else if cc.passive {
        format!(" SCROLL ↓{up} · wheel down or q to leave · v select · / search ")
    } else {
        let s = match (cc.anchor, cc.linewise) {
            (None, _) => "",
            (_, false) => " VISUAL",
            (_, true) => " V-LINE",
        };
        let m = if cc.search.is_empty() { String::new() } else { format!(" · /{}", cc.search) };
        format!(" COPY{s} ↓{up}{m} · v V select · y copy · / search · q ")
    };
    let w = r.width as usize;
    let msg: String = msg.chars().take(w).collect();
    f.render_widget(Line::from(format!("{msg:<w$}").fg(Color::Black).bg(Color::Yellow)), Rect { y: r.y + r.height - 1, height: 1, ..r });
}

pub fn enter(app: &mut App, passive: bool) {
    let c = app.conv.borrow();
    app.tl.hold.set(Some(c.top));
    let line = (c.top + c.rect.height as usize).saturating_sub(2).min(c.cells.len().saturating_sub(1));
    drop(c);
    *app.cc.borrow_mut() = Some(Cc { line, col: 0, anchor: None, linewise: false, passive, search: String::new(), editing: None, pending_g: false });
}

/// Keep the cursor on screen by moving the conversation's scroll (an offset from the bottom).
fn follow(app: &mut App) {
    let (line, total, h, top) = {
        let c = app.conv.borrow();
        let cc = app.cc.borrow();
        (cc.as_ref().map_or(0, |x| x.line), c.cells.len(), c.rect.height as usize, c.top)
    };
    let new_top = if line < top { line } else if line >= top + h.saturating_sub(1) { line + 2 - h.min(line + 2) } else { top };
    app.vm().scroll = total.saturating_sub(h).saturating_sub(new_top) as u16;
    app.conv.borrow_mut().top = new_top;
    app.tl.hold.set(Some(new_top));
}

fn is_word(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Keys in copy mode. False: not handled (passive mode lets them through).
pub fn key(app: &mut App, k: KeyEvent) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let (rows, w, h) = {
        let c = app.conv.borrow();
        (c.cells.len().max(1), c.width().max(1), c.rect.height as usize)
    };
    let mut cc_ref = app.cc.borrow_mut();
    let Some(cc) = cc_ref.as_mut() else { return false };
    if let Some(q) = cc.editing.as_mut() {
        match k.code {
            KeyCode::Esc => cc.editing = None,
            KeyCode::Backspace => {
                q.pop();
            }
            KeyCode::Enter => {
                cc.search = cc.editing.take().unwrap_or_default();
                drop(cc_ref);
                search(app, true);
                return true;
            }
            KeyCode::Char(ch) => q.push(ch),
            _ => {}
        }
        return true;
    }
    if cc.passive && !matches!(k.code, KeyCode::Char('j' | 'k' | 'v' | 'V' | '/' | 'q' | 'g' | 'G') | KeyCode::Esc | KeyCode::Up | KeyCode::Down) {
        // typing ends wheel-scrolling and goes on as usual
        *cc_ref = None;
        return false;
    }
    cc.passive = false;
    let g = std::mem::take(&mut cc.pending_g);
    let row = |cc: &Cc| app.conv.borrow().cells.get(cc.line).cloned().unwrap_or_default();
    match k.code {
        KeyCode::Char('j') | KeyCode::Down => cc.line = (cc.line + 1).min(rows - 1),
        KeyCode::Char('k') | KeyCode::Up => cc.line = cc.line.saturating_sub(1),
        KeyCode::Char('h') | KeyCode::Left => cc.col = cc.col.saturating_sub(1),
        KeyCode::Char('l') | KeyCode::Right => cc.col = (cc.col + 1).min(w - 1),
        KeyCode::Char('0') => cc.col = 0,
        KeyCode::Char('$') => cc.col = row(cc).iter().rposition(|s| !s.trim().is_empty()).unwrap_or(0),
        KeyCode::Char('^') => cc.col = row(cc).iter().position(|s| !s.trim().is_empty()).unwrap_or(0),
        KeyCode::Char('w') => {
            let r = row(cc);
            let mut x = cc.col;
            while x < r.len() && is_word(&r[x]) {
                x += 1;
            }
            while x < r.len() && !is_word(&r[x]) {
                x += 1;
            }
            cc.col = x.min(w - 1);
        }
        KeyCode::Char('b') if !ctrl => {
            let r = row(cc);
            let mut x = cc.col.saturating_sub(1);
            while x > 0 && !is_word(&r[x]) {
                x -= 1;
            }
            while x > 0 && is_word(&r[x - 1]) {
                x -= 1;
            }
            cc.col = x;
        }
        KeyCode::Char('g') if g => cc.line = 0,
        KeyCode::Char('g') => cc.pending_g = true,
        KeyCode::Char('G') => cc.line = rows - 1,
        KeyCode::Char('d') if ctrl => cc.line = (cc.line + h / 2).min(rows - 1),
        KeyCode::Char('u') if ctrl => cc.line = cc.line.saturating_sub(h / 2),
        KeyCode::Char('f') if ctrl => cc.line = (cc.line + h).min(rows - 1),
        KeyCode::Char('b') if ctrl => cc.line = cc.line.saturating_sub(h),
        KeyCode::Char('H') => cc.line = app.conv.borrow().top,
        KeyCode::Char('M') => cc.line = app.conv.borrow().top + h / 2,
        KeyCode::Char('L') => cc.line = (app.conv.borrow().top + h).saturating_sub(2),
        KeyCode::Char('v') | KeyCode::Char('V') => {
            let lw = k.code == KeyCode::Char('V');
            if cc.anchor.is_some() && cc.linewise == lw {
                cc.anchor = None;
            } else {
                cc.anchor.get_or_insert((cc.line, cc.col));
                cc.linewise = lw;
            }
        }
        KeyCode::Char('o') => {
            if let Some(a) = cc.anchor {
                cc.anchor = Some((cc.line, cc.col));
                (cc.line, cc.col) = a;
            }
        }
        KeyCode::Char('/') => cc.editing = Some(String::new()),
        KeyCode::Char('n') | KeyCode::Char('N') => {
            let fwd = k.code == KeyCode::Char('n');
            drop(cc_ref);
            search(app, fwd);
            return true;
        }
        KeyCode::Char('y') | KeyCode::Enter => {
            let a = cc.anchor.unwrap_or((cc.line, 0));
            let lw = cc.anchor.is_none() || cc.linewise;
            let end = (cc.line, cc.col);
            drop(cc_ref);
            let text = selected_text(&app.conv.borrow(), a, end, lw);
            crate::term::osc52(&text);
            let n = text.lines().count();
            app.toast = Some(format!("Copied {} chars, {n} line{} (OSC 52)", text.chars().count(), if n == 1 { "" } else { "s" }));
            *app.cc.borrow_mut() = None;
            return true;
        }
        KeyCode::Esc if cc.anchor.is_some() => cc.anchor = None,
        KeyCode::Esc | KeyCode::Char('q') => {
            *cc_ref = None;
            drop(cc_ref);
            app.vm().scroll = 0;
            app.tl.hold.set(None);
            return true;
        }
        _ => {}
    }
    drop(cc_ref);
    follow(app);
    true
}

fn search(app: &mut App, fwd: bool) {
    let mut cc_ref = app.cc.borrow_mut();
    let Some(cc) = cc_ref.as_mut() else { return };
    let q = cc.search.to_lowercase();
    if q.is_empty() {
        return;
    }
    let c = app.conv.borrow();
    let rows = c.cells.len();
    for step in 1..=rows {
        let r = if fwd { (cc.line + step) % rows } else { (cc.line + rows - step % rows) % rows };
        let text: String = c.cells[r].concat().to_lowercase();
        if let Some(byte) = text.find(&q) {
            cc.line = r;
            cc.col = text[..byte].chars().count();
            break;
        }
    }
    drop(c);
    drop(cc_ref);
    follow(app);
}

/// Screen position → conversation (row, col), if it's on the conversation.
pub fn at(app: &App, x: u16, y: u16) -> Option<(usize, usize)> {
    let c = app.conv.borrow();
    let r = c.rect;
    (x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height).then(|| (c.top + (y - r.y) as usize, (x - r.x) as usize))
}

/// Mouse drag: select, and copy on release (as in a Terminal).
pub fn drag_end(app: &mut App) {
    if let Some((a, b)) = app.cdrag.take() {
        if a != b {
            let text = selected_text(&app.conv.borrow(), a, b, false);
            crate::term::osc52(&text);
            app.toast = Some(format!("Copied {} chars (OSC 52)", text.chars().count()));
        } else if app.v().obj == crate::Obj::Thread(1) {
            crate::conv::click(app, a.0, a.1);
        }
    }
}
