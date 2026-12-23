//! PROTOTYPE composer drawing (soodoh/stead#444): Markdown styling, chips, the popover in
//! three layouts, the pending messages in three layouts, and what docks around them.

use crate::comp::*;
use crate::keymap::Ctx;
use crate::ui::{hit, trunc};
use crate::{App, Focus, Hit, View};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;

const DIM: Color = Color::DarkGray;
const ACCENT: Color = Color::Cyan;
const SEL: Color = Color::Rgb(50, 50, 80);
const PILL: Color = Color::Rgb(45, 45, 60);

pub fn kind_color(k: Kind) -> Color {
    match k {
        Kind::Command => Color::Blue,
        Kind::Skill => Color::Magenta,
        Kind::File => Color::Cyan,
        Kind::Image => Color::Green,
    }
}

/// The Markdown style of each cell. Markers stay, dimmed.
fn styles(cells: &[Cell]) -> Vec<Style> {
    let ch = flat(cells);
    let mut out = vec![Style::new(); ch.len()];
    let dim = Style::new().fg(DIM);
    let code = Style::new().fg(Color::Yellow);
    let mut ls = 0;
    let mut fence = false;
    while ls <= ch.len() {
        let le = (ls..ch.len()).find(|i| ch[*i] == '\n').unwrap_or(ch.len());
        let line: String = ch[ls..le].iter().collect();
        if line.trim_start().starts_with("```") {
            fence = !fence;
            out[ls..le].fill(dim);
        } else if fence {
            out[ls..le].fill(code);
        } else {
            let hashes = line.chars().take_while(|c| *c == '#').count();
            let mut i = ls;
            if (1..=6).contains(&hashes) && line.chars().nth(hashes) == Some(' ') {
                out[ls..le].fill(Style::new().bold());
                out[ls..ls + hashes].fill(dim);
                i += hashes;
            } else if let Some(m) = marker(&line) {
                let n = m[0].chars().count();
                let quote = m.get(6).is_some();
                out[ls..ls + n].fill(if quote { dim } else { Style::new().fg(ACCENT) });
                if quote {
                    out[ls + n..le].fill(Style::new().italic().fg(Color::Gray));
                }
                i += n;
            }
            inline(&ch, i, le, &mut out);
        }
        ls = le + 1;
    }
    out
}

fn inline(ch: &[char], mut i: usize, le: usize, out: &mut [Style]) {
    let dim = Style::new().fg(DIM);
    let find = |from: usize, pat: &[char]| (from..le.saturating_sub(pat.len() - 1)).find(|j| ch[*j..*j + pat.len()] == *pat);
    while i < le {
        let two = i + 1 < le && ch[i + 1] == ch[i];
        let free = |i: usize| i == 0 || !ch[i - 1].is_alphanumeric();
        let (n, m) = match ch[i] {
            '`' => (1, Modifier::empty()),
            '*' if two => (2, Modifier::BOLD),
            '_' if two && free(i) => (2, Modifier::BOLD),
            '~' if two => (2, Modifier::CROSSED_OUT),
            '*' => (1, Modifier::ITALIC),
            '_' if free(i) => (1, Modifier::ITALIC),
            '[' => {
                if let Some(a) = find(i + 1, &[']', '(']) {
                    if let Some(b) = find(a + 2, &[')']) {
                        out[i..=b].fill(dim);
                        out[i + 1..a].fill(Style::new().fg(Color::Blue).underlined());
                        i = b + 1;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let pat = ch[i..i + n].to_vec();
        let end = find(i + n, &pat).filter(|e| *e > i + n && !ch[i + n].is_whitespace() && !ch[*e - 1].is_whitespace());
        let Some(e) = end else {
            i += n;
            continue;
        };
        for s in &mut out[i + n..e] {
            *s = if ch[i] == '`' { Style::new().fg(Color::Yellow) } else { s.add_modifier(m) };
        }
        out[i..i + n].fill(dim);
        out[e..e + n].fill(dim);
        i = e + n;
    }
}

fn chip_style(k: Kind, look: usize) -> Style {
    let s = Style::new().fg(kind_color(k)).bold();
    if look == 0 { s.bg(PILL) } else { s }
}

/// Cells as wrapped, styled lines. `block` is the cell a NORMAL cursor is on.
fn draw_rows(cells: &[Cell], width: usize, look: usize, block: Option<usize>) -> Vec<Line<'static>> {
    let st = styles(cells);
    rows(cells, width, look)
        .iter()
        .map(|r| {
            let mut v: Vec<Span> = vec![" ".repeat(r.indent).into()];
            for i in r.start..r.end {
                let s = match &cells[i] {
                    Cell::Chip(k, _) => chip_style(*k, look),
                    _ => st[i],
                };
                let s = if block == Some(i) { s.reversed() } else { s };
                v.push(Span::styled(cell_text(&cells[i], look, width - r.indent), s));
            }
            Line::from(v)
        })
        .collect()
}

/// A sent message: a right-aligned bubble with its chips.
pub fn bubble(cells: &[Cell], w: usize, look: usize, waiting: Option<Span<'static>>, sel: bool) -> Vec<Line<'static>> {
    let lines = draw_rows(cells, (w * 4 / 5).max(20).min(w) - 4, look, None);
    let bw = lines.iter().map(Line::width).max().unwrap_or(0);
    let bg = if sel { SEL } else { Color::Rgb(45, 45, 58) };
    let mut out = vec![];
    for l in lines {
        let fill = bw - l.width();
        let mut v: Vec<Span> = vec![" ".repeat(w.saturating_sub(bw + 4)).into()];
        let edge = |s: &str| if waiting.is_some() { Span::raw(s.to_string()).fg(DIM) } else { Span::raw(" ").bg(bg) };
        v.push(edge("┊"));
        v.push(if waiting.is_some() { " ".into() } else { " ".bg(bg) });
        for s in l.spans {
            v.push(if waiting.is_some() && !sel { s.add_modifier(Modifier::DIM) } else if s.style.bg.is_none() { s.bg(bg) } else { s });
        }
        let pad = Span::raw(" ".repeat(fill + 1));
        v.push(if waiting.is_some() { pad } else { pad.bg(bg) });
        v.push(edge("┊"));
        out.push(Line::from(v));
    }
    if let Some(s) = waiting {
        out.push(Line::from(vec![" ".repeat(w.saturating_sub(s.width() + 1)).into(), s]));
    }
    out
}

fn state_of(app: &App, c: &Comp, i: usize) -> Span<'static> {
    if c.edit.as_ref().is_some_and(|e| e.at == i) {
        return "✎ editing".fg(Color::Yellow);
    }
    match c.pend[i].state {
        PState::Queued => "◷ queued".fg(DIM),
        PState::Sent if HARNESSES[app.pvars.harness].says_read => "↑ sent, unread".fg(ACCENT),
        PState::Sent => "↑ sent".fg(ACCENT),
    }
}

/// What the conversation ends with: messages sent here, and with F3 = B the pending ones.
pub fn tail(app: &App, id: usize, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    let Some(c) = app.comps.get(&id) else { return out };
    let look = app.pvars.chip;
    for m in &c.log {
        out.push(Line::from(""));
        out.extend(bubble(m, w, look, None, false));
    }
    if c.working && !c.question {
        out.push(Line::from(""));
        out.push(Line::from("● Working…".fg(Color::Yellow)));
    }
    if app.pvars.strip == 1 {
        for (i, p) in c.pend.iter().enumerate() {
            out.push(Line::from(""));
            out.extend(bubble(&p.cells, w, look, Some(state_of(app, c, i)), c.psel == Some(i)));
        }
    }
    out
}

fn one_line(cells: &[Cell], look: usize, w: usize) -> Vec<Span<'static>> {
    let st = styles(cells);
    let mut v = vec![];
    let mut used = 0;
    for (i, c) in cells.iter().enumerate() {
        let t = if c.is_nl() { " ⏎ ".to_string() } else { cell_text(c, look, 30) };
        let s = if let Cell::Chip(k, _) = c { chip_style(*k, look) } else if c.is_nl() { Style::new().fg(DIM) } else { st[i] };
        let s = Span::styled(t, s);
        if used + s.width() >= w {
            v.push("…".into());
            break;
        }
        used += s.width();
        v.push(s);
    }
    v
}

const KEYS: &str = "e edit  d cancel  J/K move  ! send now";

/// The pending messages above the composer (F3 = A or C), then the question or banner.
fn dock(app: &App, c: &Comp, w: usize, tall: bool) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
    let mut d: Vec<Line> = vec![];
    let mut hits = vec![];
    let look = app.pvars.chip;
    let n = c.pend.len();
    let edit_key = app.first_key(Ctx::Global, "edit_pending");
    let open = app.pvars.strip == 0 || app.pvars.strip == 2 && c.psel.is_some();
    if n > 0 && app.pvars.strip == 2 && !open {
        let sent = c.pend.iter().filter(|p| p.state == PState::Sent).count();
        let mut v: Vec<Span> = vec![" ".into()];
        if sent > 0 {
            v.push(format!("↑ {sent} sent").fg(ACCENT));
        }
        if sent > 0 && n > sent {
            v.push(" · ".fg(DIM));
        }
        if n > sent {
            v.push(format!("◷ {} queued", n - sent).fg(Color::Gray));
        }
        v.push(" │ ".fg(DIM));
        let used: usize = v.iter().map(Span::width).sum();
        let right = format!(" {edit_key} edit ");
        let room = w.saturating_sub(used + right.chars().count() + 1);
        let at = c.edit.as_ref().map_or(n - 1, |e| e.at);
        let t = one_line(&c.pend[at].cells, look, room);
        let tw: usize = t.iter().map(Span::width).sum();
        v.extend(t);
        v.push(" ".repeat(room.saturating_sub(tw)).into());
        v.push(right.fg(DIM));
        hits.push((d.len(), at));
        d.push(Line::from(v));
    } else if n > 0 && open {
        let max = if tall { 6 } else { 3 };
        let at = c.psel.or(c.edit.as_ref().map(|e| e.at)).unwrap_or(0);
        let first = (at + 1).saturating_sub(max).min(n.saturating_sub(max));
        for i in first..n.min(first + max) {
            let sel = c.psel == Some(i);
            let s = state_of(app, c, i);
            let pad = 15usize.saturating_sub(s.width());
            let hint = if sel && w > 90 { format!(" {KEYS} ") } else if i == n - 1 && c.psel.is_none() { format!(" {edit_key} edit ") } else { String::new() };
            let room = w.saturating_sub(17 + hint.chars().count());
            let t = one_line(&c.pend[i].cells, look, room);
            let tw: usize = t.iter().map(Span::width).sum();
            let mut v: Vec<Span> = vec![" ".into(), s, " ".repeat(pad).into()];
            v.extend(t);
            v.push(" ".repeat(room.saturating_sub(tw)).into());
            v.push(hint.fg(DIM));
            hits.push((d.len(), i));
            let l = Line::from(v);
            d.push(if sel { l.bg(SEL) } else { l });
        }
        let hidden = n.saturating_sub(max);
        if hidden > 0 {
            d.push(Line::from(format!("  … {hidden} more").fg(DIM)));
        }
        if c.psel.is_some() && w <= 90 {
            d.push(Line::from(format!("  {}", trunc(KEYS, w - 3)).fg(DIM)));
        }
    }
    if c.question {
        d.push(Line::from(vec![" ◆ ".fg(Color::Magenta), "Which build strategy should CI use?".bold()]));
        for (i, o) in ["Vendor Zig and build", "Prebuilt archive per target", "Both, prebuilt with a Zig fallback"].iter().enumerate() {
            d.push(Line::from(vec![format!("   {} ", i + 1).fg(Color::Magenta).bold(), (*o).into()]));
        }
    }
    if c.limited {
        d.push(Line::from(vec![" ⏸ Usage limit · resets 14:00 ".fg(Color::LightRed), trunc("  Resume now · Resume at reset · Switch profile", w.saturating_sub(31)).fg(DIM)]));
    }
    (d, hits)
}

pub struct Parts {
    dock: Vec<Line<'static>>,
    hits: Vec<(usize, usize)>,
    text_w: u16,
    pub dock_h: u16,
    pub comp_h: u16,
}

pub fn measure(app: &App, id: usize, col: Rect, total: u16) -> Parts {
    let empty = Comp::default();
    let c = app.comps.get(&id).unwrap_or(&empty);
    let (dock, hits) = dock(app, c, col.width.into(), total >= 30);
    let text_w = col.width.saturating_sub(4);
    c.width.set(text_w.saturating_sub(1));
    let n = if let (true, Some(s), true) = (c.cells.is_empty(), c.suggestion, c.edit.is_none()) {
        rows(&parse(s), usize::from(text_w).saturating_sub(5), 2).len()
    } else {
        rows(&c.cells, usize::from(text_w).saturating_sub(1), app.pvars.chip).len()
    };
    // a third of the height, borders included
    Parts { dock_h: dock.len() as u16, dock, hits, text_w, comp_h: (n as u16 + 2).min((total / 3).max(3)) }
}

pub fn draw_dock(f: &mut Frame, r: Rect, app: &App, p: &Parts) {
    f.render_widget(Paragraph::new(p.dock.clone()), r);
    for (row, i) in &p.hits {
        hit(app, Rect { y: r.y + *row as u16, height: 1, ..r }, Hit::Pend(*i));
    }
}

pub fn draw_composer(f: &mut Frame, r: Rect, app: &App, v: &View, id: usize, p: &Parts) {
    let empty = Comp::default();
    let c = app.comps.get(&id).unwrap_or(&empty);
    let h = &HARNESSES[app.pvars.harness];
    let focused = v.focus == Focus::Composer && v.options.is_none() && v.picker.is_none() && c.psel.is_none();
    let color = if c.question { Color::Magenta } else if c.edit.is_some() { Color::Yellow } else { ACCENT };
    let other = app.first_key(Ctx::Global, "send_other");
    let hint = if let Some(e) = &c.edit {
        format!(" editing {}/{} · Enter saves · empty cancels ", e.at + 1, c.pend.len())
    } else if c.question {
        format!(" Enter answers · {other} queues ")
    } else if c.working && h.steer {
        format!(" Enter steers · {other} queues ")
    } else if c.working {
        format!(" Enter queues · {other} interrupts and sends ")
    } else {
        String::new()
    };
    let mut b = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(if focused { color } else { Color::Rgb(70, 70, 80) }));
    if !hint.is_empty() {
        b = b.title_bottom(Line::from(trunc(&hint, usize::from(r.width).saturating_sub(12)).fg(if c.edit.is_some() { color } else { DIM })));
    }
    if let Some(m) = app.mode_label() {
        let l = &app.ui.modes[m];
        b = b.title_bottom(Line::from(format!(" {} ", l.text).fg(Color::Black).bg(l.color)).right_aligned());
    }
    let inner = b.inner(r);
    let text = Rect { x: inner.x + 1, width: p.text_w, ..inner };
    let look = app.pvars.chip;
    let w = usize::from(text.width).saturating_sub(1);
    let hgt = usize::from(text.height);
    let (lines, cur, first) = if c.cells.is_empty() {
        let lines = if let (Some(s), true) = (c.suggestion, c.edit.is_none()) {
            let mut l = draw_rows(&parse(s), w.saturating_sub(4), 2, None);
            for x in &mut l {
                for s in &mut x.spans {
                    s.style = Style::new().fg(DIM).italic();
                }
            }
            l.last_mut().unwrap().spans.extend(["  ".into(), " Tab ".fg(Color::Gray).bg(PILL)]);
            l
        } else {
            let ph = if c.question { "Or type your own answer" } else if c.edit.is_some() { "Empty: Enter cancels this message" } else { "Ask anything · / commands · $ skills · @ files" };
            vec![Line::from(trunc(ph, w).fg(DIM))]
        };
        (lines, (0, 0), 0)
    } else {
        let rs = rows(&c.cells, w, look);
        let cr = row_of(&rs, c.cur);
        let col: usize = rs[cr].indent + c.cells[rs[cr].start..c.cur].iter().map(|x| Span::raw(cell_text(x, look, w)).width()).sum::<usize>();
        let old = c.geom.get().first.min(rs.len().saturating_sub(hgt));
        let first = if cr < old { cr } else { old.max((cr + 1).saturating_sub(hgt)) };
        if first > 0 {
            b = b.title_top(Line::from(format!(" ↑ {first} ").fg(DIM)).alignment(Alignment::Right));
        }
        if first + hgt < rs.len() {
            b = b.title_top(Line::from(format!(" ↓ {} ", rs.len() - first - hgt).fg(DIM)).alignment(Alignment::Right));
        }
        let block = (focused && v.normal).then_some(c.cur).filter(|i| matches!(c.cells.get(*i), Some(Cell::Chip(..))));
        (draw_rows(&c.cells, w, look, block), (col, cr - first), first)
    };
    f.render_widget(b, r);
    hit(app, r, Hit::Composer);
    c.geom.set(Geom { text, first });
    f.render_widget(Paragraph::new(lines.into_iter().skip(first).take(hgt).collect::<Vec<_>>()), text);
    if focused {
        f.set_cursor_position((text.x + (cur.0 as u16).min(text.width.saturating_sub(1)), text.y + cur.1 as u16));
    }
}

fn marked(name: &str, hits: &[usize], base: Style, w: usize) -> Vec<Span<'static>> {
    // long paths lose their start, since the file name matters most
    let n = name.chars().count();
    let skip = if n > w { n - w + 1 } else { 0 };
    let mut v: Vec<Span> = vec![];
    if skip > 0 {
        v.push(Span::styled("…", base));
    }
    for (i, c) in name.chars().enumerate().skip(skip) {
        v.push(Span::styled(c.to_string(), if hits.contains(&i) { base.fg(Color::Yellow).bold() } else { base }));
    }
    v
}

fn icon(k: Kind) -> Span<'static> {
    let s = chip_label(k, "/x", 1);
    Span::raw(s.chars().take(1).collect::<String>()).fg(kind_color(k))
}

fn src(e: &Entry, h: &str) -> String {
    match (e.kind, e.src) {
        (Kind::Command, "harness") => h.into(),
        (Kind::Skill, s) => format!("{s} skill"),
        (_, s) => s.into(),
    }
}

/// The popover, over whatever is above the composer. `comp` is the composer's box.
pub fn draw_popover(f: &mut Frame, body: Rect, comp: Rect, app: &App, v: &View, id: usize) {
    let Some(c) = app.comps.get(&id) else { return };
    if v.focus != Focus::Composer || v.options.is_some() || v.picker.is_some() {
        return;
    }
    let Some(p) = c.popover(v.normal) else { return };
    let n = p.items.len();
    let sel = c.sel.min(n - 1);
    let room = comp.y.saturating_sub(body.y);
    let h = HARNESSES[app.pvars.harness].name;
    let files = p.items[0].0.kind == Kind::File;
    let count = format!(" {}/{n} ", sel + 1);
    match app.pvars.pop {
        0 => {
            let hgt = (n as u16).min(8).min(room.saturating_sub(2));
            let r = Rect { x: comp.x, y: comp.y - hgt - 2, width: comp.width, height: hgt + 2 };
            f.render_widget(Clear, r);
            let b = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(DIM)).title(p.title.bold()).title(Line::from(count.fg(DIM)).right_aligned());
            let inner = b.inner(r);
            f.render_widget(b, r);
            let w = usize::from(inner.width);
            let nw = if files { w.saturating_sub(4) } else { 20.min(w / 2) };
            let sw = if files || w < 60 { 0 } else { 15 };
            let first = (sel + 1).saturating_sub(hgt.into());
            for (row, (i, (e, m))) in p.items.iter().enumerate().skip(first).take(hgt.into()).enumerate() {
                let rr = Rect { y: inner.y + row as u16, height: 1, ..inner };
                let mut l: Vec<Span> = vec![" ".into(), icon(e.kind), " ".into()];
                l.extend(marked(e.name, m, Style::new(), nw));
                l.push(" ".repeat((nw + 1).saturating_sub(e.name.chars().count())).into());
                if !files {
                    let dw = w.saturating_sub(nw + sw + 6);
                    l.push(format!("{:<dw$} ", trunc(e.desc, dw)).fg(DIM));
                    if sw > 0 {
                        l.push(format!("{:>sw$}", src(e, h)).fg(DIM));
                    }
                }
                f.render_widget(Paragraph::new(Line::from(l)).style(if i == sel { Style::new().bg(SEL) } else { Style::new() }), rr);
                hit(app, rr, Hit::Pop(i));
            }
        }
        1 => {
            // under the token, with the selected entry in full beside or below it
            let g = c.geom.get();
            let lw = if files { 44 } else { 26 }.min(comp.width);
            let side = !files && comp.width >= 80;
            let hgt = (n as u16).min(6).min(room.saturating_sub(if side || files { 2 } else { 5 }));
            let total_w = if side { 76.min(comp.width) } else if files { lw } else { comp.width.min(56) };
            let rs = rows(&c.cells, usize::from(g.text.width).saturating_sub(1), app.pvars.chip);
            let row = row_of(&rs, p.start);
            let tx: usize = rs[row].indent + c.cells[rs[row].start..p.start].iter().map(|x| cell_text(x, app.pvars.chip, 60).chars().count()).sum::<usize>();
            let x = (g.text.x + tx as u16).saturating_sub(2).min(comp.x + comp.width - total_w);
            let detail = if side || files { 0 } else { 3 };
            let r = Rect { x, y: comp.y - hgt - 2 - detail, width: total_w, height: hgt + 2 + detail };
            f.render_widget(Clear, r);
            let b = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(DIM)).title_bottom(Line::from(count.fg(DIM)).right_aligned());
            let inner = b.inner(r);
            f.render_widget(b, r);
            let list_w = if side { lw } else { inner.width };
            let first = (sel + 1).saturating_sub(hgt.into());
            for (row, (i, (e, m))) in p.items.iter().enumerate().skip(first).take(hgt.into()).enumerate() {
                let rr = Rect { y: inner.y + row as u16, height: 1, width: list_w, ..inner };
                let mut l: Vec<Span> = vec![" ".into(), icon(e.kind), " ".into()];
                l.extend(marked(e.name, m, Style::new(), usize::from(list_w).saturating_sub(4)));
                f.render_widget(Paragraph::new(Line::from(l)).style(if i == sel { Style::new().bg(SEL) } else { Style::new() }), rr);
                hit(app, rr, Hit::Pop(i));
            }
            if !files {
                let e = p.items[sel].0;
                let d = if side { Rect { x: inner.x + lw + 1, width: inner.width.saturating_sub(lw + 2), ..inner } } else { Rect { x: inner.x + 1, y: inner.y + hgt, width: inner.width.saturating_sub(2), height: detail } };
                let mut t = vec![Line::from(src(e, h).fg(kind_color(e.kind)))];
                t.extend(crate::ui::wrap(e.desc, d.width.into()).into_iter().map(|l| Line::from(l.fg(Color::Gray))));
                f.render_widget(Paragraph::new(t), d);
            }
        }
        _ => {
            // no box: rows grow out of the composer, under a heading per source
            let mut out: Vec<(Line, Option<usize>)> = vec![];
            let mut last = String::new();
            let w = usize::from(comp.width);
            let mut order: Vec<usize> = (0..n).collect();
            if c.cells.len() - p.start <= 1 {
                order.sort_by_key(|i| p.items[*i].0.kind != Kind::Command);
            }
            let mut sel_row = 0;
            for i in order {
                let (e, m) = &p.items[i];
                let s = if files { "Files".into() } else { src(e, h) };
                if s != last {
                    out.push((Line::from(format!(" {s} ").fg(if files { DIM } else { kind_color(e.kind) }).bold()), None));
                    last = s;
                }
                if i == sel {
                    sel_row = out.len();
                }
                let mut l: Vec<Span> = vec!["   ".into()];
                l.extend(marked(e.name, m, if i == sel { Style::new().bold() } else { Style::new() }, w - 4));
                let used = 5 + e.name.chars().count();
                l.push(format!("  {}", trunc(e.desc, w.saturating_sub(used))).fg(DIM));
                let l = Line::from(l);
                out.push((if i == sel { l.bg(SEL) } else { l }, Some(i)));
            }
            let hgt = (out.len() as u16).min(12).min(room.saturating_sub(1));
            let r = Rect { x: comp.x, y: comp.y - hgt - 1, width: comp.width, height: hgt + 1 };
            f.render_widget(Clear, r);
            f.render_widget(Line::from("─".repeat(w).fg(DIM)), Rect { height: 1, ..r });
            let first = (sel_row + 2).saturating_sub(hgt.into()).min(out.len() - usize::from(hgt));
            for (row, (l, i)) in out.into_iter().skip(first).take(hgt.into()).enumerate() {
                let rr = Rect { y: r.y + 1 + row as u16, height: 1, ..r };
                f.render_widget(Paragraph::new(l.clone()).style(l.style), rr);
                if let Some(i) = i {
                    hit(app, rr, Hit::Pop(i));
                }
            }
        }
    }
}
