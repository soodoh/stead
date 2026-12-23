//! PROTOTYPE streaming Markdown (soodoh/stead#445). Renders a prefix of a message so that
//! nothing already drawn changes shape when more arrives: half-finished markers are held back,
//! an open `**` or backtick is styled as if closed, and tables appear row by row.
//! Real stead uses pulldown-cmark and syntect; the holding-back rules are what this tests.

use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};

const DIM: Color = Color::DarkGray;
type Chars = Vec<(char, Style)>;

pub fn cw(c: char) -> usize {
    if c.is_ascii() { 1 } else { Span::raw(c.to_string()).width() }
}
fn width(c: &[(char, Style)]) -> usize {
    c.iter().map(|x| cw(x.0)).sum()
}
fn spans(c: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut out: Vec<Span> = vec![];
    for (ch, s) in c {
        match out.last_mut() {
            Some(l) if l.style == *s => l.content.to_mut().push(*ch),
            _ => out.push(Span::styled(ch.to_string(), *s)),
        }
    }
    out
}

/// Inline Markdown to styled characters. `open`: this text is still arriving.
fn inline(s: &str, base: Style, open: bool) -> Chars {
    let ch: Vec<char> = s.chars().collect();
    let mut out: Chars = vec![];
    let mut i = 0;
    let find = |from: usize, pat: &[char]| (from..(ch.len() + 1).saturating_sub(pat.len())).find(|j| ch[*j..*j + pat.len()] == *pat);
    let link = base.fg(Color::Blue).underlined();
    while i < ch.len() {
        let two = ch.get(i + 1) == Some(&ch[i]);
        let start = i == 0 || !ch[i - 1].is_alphanumeric();
        let pat: Option<(usize, Style)> = match ch[i] {
            '`' => Some((1, base.fg(Color::Yellow))),
            '*' if two => Some((2, base.add_modifier(Modifier::BOLD))),
            '~' if two => Some((2, base.add_modifier(Modifier::CROSSED_OUT))),
            '*' => Some((1, base.add_modifier(Modifier::ITALIC))),
            '_' if start => Some((1, base.add_modifier(Modifier::ITALIC))),
            _ => None,
        };
        if let Some((n, st)) = pat {
            let p = ch[i..i + n].to_vec();
            let end = find(i + n, &p).filter(|e| *e > i + n);
            let spaced = ch.get(i + n).is_some_and(|c| c.is_whitespace());
            if (end.is_some() || open) && !spaced {
                let e = end.unwrap_or(ch.len());
                let body: String = ch[i + n..e].iter().collect();
                if ch[i] == '`' {
                    out.extend(body.chars().map(|c| (c, st)));
                } else {
                    out.extend(inline(body.trim_end_matches(['*', '~']), st, false));
                }
                i = e + n;
                continue;
            }
        }
        if ch[i] == '[' {
            let close = find(i + 1, &[']']);
            let url = close.filter(|c| ch.get(c + 1) == Some(&'('));
            let done = url.and_then(|c| find(c + 2, &[')']));
            if url.is_some() && (done.is_some() || open) || open && close.is_none_or(|c| c + 1 == ch.len()) {
                let e = close.unwrap_or(ch.len());
                out.extend(ch[i + 1..e].iter().map(|c| (*c, link)));
                i = done.map_or(ch.len(), |d| d + 1);
                continue;
            }
        }
        if start && ch[i..].starts_with(&['h', 't', 't', 'p', 's', ':']) {
            while i < ch.len() && !ch[i].is_whitespace() && ch[i] != ')' {
                out.push((ch[i], link));
                i += 1;
            }
            continue;
        }
        out.push((ch[i], base));
        i += 1;
    }
    out
}

/// Greedy word wrap; words longer than the line break.
fn wrap(c: &[(char, Style)], w: usize) -> Vec<Chars> {
    let w = w.max(4);
    let mut out: Vec<Chars> = vec![];
    let mut cur: Chars = vec![];
    let mut i = 0;
    while i < c.len() {
        let sp = c[i].0 == ' ';
        let mut j = i;
        while j < c.len() && (c[j].0 == ' ') == sp {
            j += 1;
        }
        let word = &c[i..j];
        i = j;
        if width(&cur) + width(word) <= w {
            cur.extend_from_slice(word);
            continue;
        }
        if sp {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        if !cur.is_empty() {
            while cur.last().is_some_and(|x| x.0 == ' ') {
                cur.pop();
            }
            out.push(std::mem::take(&mut cur));
        }
        for x in word {
            if width(&cur) + cw(x.0) > w {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(*x);
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn hang(first: Vec<Span<'static>>, rest: usize, body: &[(char, Style)], w: usize) -> Vec<Line<'static>> {
    let mut first = Some(first);
    wrap(body, w.saturating_sub(rest))
        .iter()
        .map(|l| {
            let mut v = first.take().unwrap_or_else(|| vec![" ".repeat(rest).into()]);
            v.extend(spans(l));
            Line::from(v)
        })
        .collect()
}

pub fn plain(s: &str, st: Style, w: usize) -> Vec<Line<'static>> {
    s.split('\n').flat_map(|l| wrap(&l.chars().map(|c| (c, st)).collect::<Chars>(), w)).map(|l| Line::from(spans(&l))).collect()
}

fn code(line: &str) -> Chars {
    const KW: &[&str] = &["let", "fn", "async", "await", "if", "else", "match", "return", "for", "in", "while", "pub", "struct", "impl", "use", "mut", "const", "loop"];
    let base = Style::new();
    let t = line.trim_start();
    if t.starts_with("//") || t.starts_with('#') {
        return line.chars().map(|c| (c, base.fg(DIM))).collect();
    }
    let ch: Vec<char> = line.chars().collect();
    let mut out: Chars = vec![];
    let mut i = 0;
    while i < ch.len() {
        let mut j = i + 1;
        let st = if ch[i] == '"' {
            while j < ch.len() && ch[j] != '"' {
                j += 1;
            }
            j = (j + 1).min(ch.len());
            base.fg(Color::Green)
        } else if ch[i].is_alphanumeric() || ch[i] == '_' {
            while j < ch.len() && (ch[j].is_alphanumeric() || ch[j] == '_') {
                j += 1;
            }
            let w: String = ch[i..j].iter().collect();
            if KW.contains(&w.as_str()) { base.fg(Color::Magenta) } else if ch[i].is_ascii_digit() { base.fg(Color::Cyan) } else if ch.get(j) == Some(&'(') { base.fg(Color::Blue) } else { base }
        } else {
            base
        };
        out.extend(ch[i..j].iter().map(|c| (*c, st)));
        i = j;
    }
    out
}

fn cells(l: &str) -> Vec<String> {
    l.trim().trim_matches('|').split('|').map(|c| c.trim().to_string()).collect()
}
fn is_rule(l: &str) -> bool {
    l.contains('-') && l.trim().starts_with('|') && l.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// Fits, or its widest columns wrap, or (when a column would drop under 10 cells) one record
/// per row.
fn table(rows: &[Vec<String>], w: usize) -> Vec<Line<'static>> {
    let n = rows[0].len();
    let cell = |r: &Vec<String>, c: usize, b: bool| inline(r.get(c).map_or("", |s| s), if b { Style::new().bold() } else { Style::new() }, false);
    let mut ws: Vec<usize> = (0..n).map(|c| rows.iter().map(|r| width(&cell(r, c, false))).max().unwrap_or(1).max(1)).collect();
    let room = w.saturating_sub(3 * (n - 1));
    let mut wrapped = false;
    while ws.iter().sum::<usize>() > room {
        let m = (0..n).max_by_key(|i| ws[*i]).unwrap();
        ws[m] -= 1;
        wrapped = true;
        if ws[m] < 10 {
            let mut out = vec![];
            for (i, r) in rows.iter().enumerate().skip(1) {
                if i > 1 {
                    out.push(Line::from(""));
                }
                out.extend(hang(vec![], 0, &cell(r, 0, true), w));
                for c in 1..n {
                    let h = format!("  {}: ", rows[0][c]);
                    let mut body: Chars = h.chars().map(|c| (c, Style::new().fg(DIM))).collect();
                    body.extend(cell(r, c, false));
                    out.extend(wrap(&body, w).iter().enumerate().map(|(i, l)| {
                        let mut v = if i > 0 { vec!["    ".into()] } else { vec![] };
                        v.extend(spans(l));
                        Line::from(v)
                    }));
                }
            }
            return out;
        }
    }
    let rule = || Line::from(ws.iter().map(|x| "─".repeat(*x)).collect::<Vec<_>>().join("─┼─").fg(DIM));
    let mut out = vec![];
    for (i, r) in rows.iter().enumerate() {
        let cs: Vec<Vec<Chars>> = (0..n).map(|c| wrap(&cell(r, c, i == 0), ws[c])).collect();
        for y in 0..cs.iter().map(Vec::len).max().unwrap_or(1) {
            let mut v: Vec<Span> = vec![];
            for c in 0..n {
                if c > 0 {
                    v.push(" │ ".fg(DIM));
                }
                let e = vec![];
                let l = cs[c].get(y).unwrap_or(&e);
                v.extend(spans(l));
                v.push(" ".repeat(ws[c].saturating_sub(width(l))).into());
            }
            out.push(Line::from(v));
        }
        if i == 0 || wrapped && i + 1 < rows.len() {
            out.push(rule());
        }
    }
    out
}

/// `open`: the message is still arriving.
pub fn render(text: &str, w: usize, open: bool) -> Vec<Line<'static>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    let mut out: Vec<Line> = vec![];
    let mut i = 0;
    let mut para = String::new();
    let flush = |para: &mut String, out: &mut Vec<Line<'static>>, tail: bool| {
        if !para.is_empty() {
            out.extend(hang(vec![], 0, &inline(para, Style::new(), tail), w));
            para.clear();
        }
    };
    while i <= last {
        let l = lines[i];
        let t = l.trim_start();
        let tail = open && i == last;
        // held back: a line that is only a marker so far could still become several things
        if tail && !t.is_empty() && (t.chars().all(|c| matches!(c, '#' | '-' | '*' | '+' | '>' | '`' | '~' | ' ')) || t.trim_end_matches(['.', ' ']).chars().all(|c| c.is_ascii_digit())) {
            break;
        }
        if let Some(lang) = t.strip_prefix("```") {
            flush(&mut para, &mut out, false);
            if tail {
                break;
            }
            out.push(Line::from(vec!["│ ".fg(DIM), lang.to_string().fg(DIM)]));
            i += 1;
            while i <= last && !lines[i].trim_start().starts_with("```") {
                if !(open && i == last && (lines[i].is_empty() || lines[i].trim_start().starts_with('`'))) {
                    for (n, c) in wrap(&code(lines[i]), w.saturating_sub(2)).iter().enumerate() {
                        let mut v: Vec<Span> = vec![if n == 0 { "│ ".fg(DIM) } else { "│↪".fg(DIM) }];
                        v.extend(spans(c));
                        out.push(Line::from(v));
                    }
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if t.starts_with('|') {
            flush(&mut para, &mut out, false);
            let mut j = i;
            while j <= last && lines[j].trim_start().starts_with('|') {
                j += 1;
            }
            // a row shows once it's complete, and the header once the rule under it is
            let end = if open && j > last { last } else { j };
            if end > i + 1 && is_rule(lines[i + 1]) {
                let rows: Vec<Vec<String>> = (i..end).filter(|k| *k != i + 1).map(|k| cells(lines[k])).collect();
                out.extend(table(&rows, w));
            } else if !open || j <= last {
                for k in i..j {
                    out.extend(plain(lines[k], Style::new(), w));
                }
            }
            i = j;
            continue;
        }
        let h = t.chars().take_while(|c| *c == '#').count();
        if t.is_empty() {
            flush(&mut para, &mut out, false);
            if i < last && out.last().is_some_and(|l| l.width() > 0) {
                out.push(Line::from(""));
            }
        } else if (1..=6).contains(&h) && t[h..].starts_with(' ') {
            flush(&mut para, &mut out, false);
            let s = Style::new().bold();
            out.extend(hang(vec![], 0, &inline(t[h..].trim(), if h < 3 { s.underlined() } else { s }, tail), w));
        } else if t == "---" {
            flush(&mut para, &mut out, false);
            out.push(Line::from("─".repeat(w).fg(DIM)));
        } else if let Some(q) = t.strip_prefix('>') {
            flush(&mut para, &mut out, false);
            for c in wrap(&inline(q.trim_start(), Style::new().italic(), tail), w.saturating_sub(2)) {
                let mut v: Vec<Span> = vec!["▎ ".fg(DIM)];
                v.extend(spans(&c));
                out.push(Line::from(v));
            }
        } else if let Some(m) = crate::comp::marker(l) {
            flush(&mut para, &mut out, false);
            let ind = m[1].len();
            let (mk, st) = match (m.get(4), m.get(3).map(|x| x.as_str())) {
                (Some(n), _) => (format!("{}. ", n.as_str()), Color::Cyan),
                (_, Some("[ ] ")) => ("☐ ".into(), DIM),
                (_, Some(_)) => ("☑ ".into(), Color::Green),
                _ => ("• ".into(), Color::Cyan),
            };
            let pad = ind + mk.chars().count();
            out.extend(hang(vec![" ".repeat(ind).into(), mk.fg(st)], pad, &inline(&l[m[0].len()..], Style::new(), tail), w));
        } else {
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(t);
            if i == last {
                flush(&mut para, &mut out, tail);
            }
        }
        i += 1;
    }
    flush(&mut para, &mut out, open);
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}
