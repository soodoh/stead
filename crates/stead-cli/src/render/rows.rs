//! Rows of the conversation: styled text, broken into rows with its links.

use std::ops::Range;

use ratatui::buffer::{Buffer, CellWidth as _};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget as _};
use stead_protocol::thread_log::NoticeLevel;
use unicode_width::UnicodeWidthStr;

use super::gutter;
use super::hyperlink::{self, Link};
use crate::app::Hit;
use crate::copy_mode::{self, Wrap};
use crate::text::{TAB, exact, is_url, matches_of, one_line, printable, truncate, urls, wrap_line};

/// How a link looks.
pub(super) const LINK: Style = Style::new().fg(Color::Blue).underlined();

/// A row, its links, and what a click on some of its columns does.
#[derive(Clone, Debug, Default)]
pub(crate) struct Row {
    pub(super) line: Line<'static>,
    pub(super) links: Vec<Link>,
    pub(super) clicks: Vec<(Range<usize>, Hit)>,
    /// What of it says something of its item, as opposed to marks, borders and labels, from the
    /// left. It is what find looks through.
    said: Vec<Said>,
    /// The columns inside the frame around it, for copy mode, if it has one. If it is all frame, they
    /// are empty.
    inside: Option<Range<usize>>,
}

/// A stretch of a row's text.
#[derive(Clone, Debug)]
struct Said {
    /// The bytes of the row's line that it has.
    bytes: Range<usize>,
    /// How it follows what is above it.
    after: Break,
}

/// How a stretch of text follows the one above it, which starts in the same column.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Break {
    /// It is a line of its own.
    Line,
    /// It goes on after these blanks, which wrapping left out.
    Blanks(Box<str>),
    /// It goes on in the middle of a word.
    Word,
}

impl Row {
    /// The row with `prefix` before it.
    pub(super) fn after(mut self, prefix: Span<'static>) -> Self {
        for said in &mut self.said {
            said.bytes.start += prefix.content.len();
            said.bytes.end += prefix.content.len();
        }
        let by = prefix.width();
        self.line.spans.insert(0, prefix);
        let shifted = self.links.into_iter().map(|link| link.shifted(by));
        self.links = shifted.collect();
        self.clicks = self
            .clicks
            .into_iter()
            .map(|(columns, hit)| (columns.start + by..columns.end + by, hit))
            .collect();
        let inside = self.inside;
        self.inside = inside.map(|columns| columns.start + by..columns.end + by);
        self
    }

    /// The row as what is inside a frame, which is whatever goes around it from here on. If it has a
    /// frame already, that stays the one.
    pub(super) fn framed(self) -> Self {
        // A blank one is inside too.
        let columns = 0..self.line.width().max(1);
        self.framed_at(columns)
    }

    /// The row with what is outside of `columns` as a frame, unless it has one already.
    pub(super) fn framed_at(mut self, columns: Range<usize>) -> Self {
        self.inside.get_or_insert(columns);
        self
    }

    /// The row as nothing but a part of a frame.
    pub(super) fn all_frame(mut self) -> Self {
        self.inside = Some(0..0);
        self
    }

    /// The column that its text starts in, and how that follows what is above it, if it is all in one
    /// stretch.
    fn stretch(&self) -> Option<(Range<usize>, &Break)> {
        let [said] = &self.said[..] else {
            return None;
        };
        let text: String = self.line.spans.iter().map(|span| &*span.content).collect();
        let start = text[..said.bytes.start].width();
        let columns = start..start + text[said.bytes.clone()].width();
        Some((columns, &said.after))
    }

    /// The row for copy mode, between the ones before and after it.
    pub(super) fn copy_line(&self, before: Option<&Self>, after: Option<&Self>) -> copy_mode::Line {
        let stretch = self.stretch();
        // How `row` goes on in `next`, which has the text in the same column.
        let goes_on = |row: &Self, next: &Self| {
            let (columns, after) = next.stretch()?;
            let is_below = row.stretch()?.0.start == columns.start;
            match after {
                Break::Line => None,
                Break::Blanks(blanks) => Some(Wrap::AtBlanks(blanks.clone())),
                Break::Word => Some(Wrap::Direct),
            }
            .filter(|_| is_below)
        };
        let is_rest = before.is_some_and(|before| goes_on(before, self).is_some());
        let wraps = after.and_then(|after| goes_on(self, after));
        let mut inside = self.inside.clone();
        if let Some((columns, _)) = stretch.filter(|_| is_rest || wraps.is_some()) {
            // Only the text goes on, without the indentation before it or the space after it.
            let inside = inside.get_or_insert(0..self.line.width());
            if is_rest {
                inside.start = columns.start;
            }
            if wraps.is_some() {
                inside.end = columns.end;
            }
        }
        copy_mode::Line {
            wraps,
            inside,
            ..copy_mode::Line::new(self.cells())
        }
    }

    /// Its cells, as they are drawn.
    fn cells(&self) -> Vec<copy_mode::Cell> {
        let area = Rect::new(0, 0, self.line.width().try_into().unwrap_or(u16::MAX), 1);
        let mut drawn = Buffer::empty(area);
        Paragraph::new(self.line.clone()).render(area, &mut drawn);
        let plain = drawn.clone();
        hyperlink::write(&mut drawn, area, &self.links);
        let mut cells = Vec::new();
        for (cell, plain) in drawn.content.into_iter().zip(plain.content) {
            let is_tail = cells.last().is_some_and(|(_, width)| *width > 1);
            let (text, width) = if is_tail {
                ("", 1)
            } else {
                (plain.symbol(), plain.cell_width())
            };
            cells.push((copy_mode::Cell::saying(cell, text), width));
        }
        cells.into_iter().map(|(cell, _)| cell).collect()
    }

    /// The row with `span` after it.
    pub(super) fn then(mut self, span: Span<'static>) -> Self {
        self.line.spans.push(span);
        self
    }

    /// The row with `other` after it, on the same line.
    pub(super) fn beside(mut self, other: Self) -> Self {
        let bytes: usize = self.line.spans.iter().map(|span| span.content.len()).sum();
        self.said.extend(other.said.into_iter().map(|said| Said {
            bytes: said.bytes.start + bytes..said.bytes.end + bytes,
            ..said
        }));
        let by = self.line.width();
        self.line.spans.extend(other.line.spans);
        let links = other.links.into_iter().map(|link| link.shifted(by));
        self.links.extend(links);
        let clicks = other
            .clicks
            .into_iter()
            .map(|(columns, hit)| (columns.start + by..columns.end + by, hit));
        self.clicks.extend(clicks);
        self
    }

    /// The row, which does this when it is clicked.
    pub(super) fn on_click(self, hit: Option<Hit>) -> Self {
        let clicks = hit
            .map(|hit| (0..self.line.width(), hit))
            .into_iter()
            .collect();
        Self { clicks, ..self }
    }

    /// The row with `style` under the styles of its text.
    pub(super) fn styled(mut self, style: Style) -> Self {
        for span in &mut self.line.spans {
            span.style = style.patch(span.style);
        }
        self
    }

    /// The row with all of its line as what it says.
    pub(super) fn all_said(mut self) -> Self {
        let bytes = 0..self.line.spans.iter().map(|span| span.content.len()).sum();
        let after = Break::Line;
        self.said = vec![Said { bytes, after }];
        self
    }

    /// The row with this span, and only it, as what it says.
    pub(super) fn saying(mut self, span: usize) -> Self {
        let length = |spans: &[Span<'_>]| spans.iter().map(|span| span.content.len()).sum();
        if span < self.line.spans.len() {
            let bytes = length(&self.line.spans[..span])..length(&self.line.spans[..=span]);
            let after = Break::Line;
            self.said = vec![Said { bytes, after }];
        }
        self
    }

    /// The row as one that says nothing of its item.
    pub(super) fn label(mut self) -> Self {
        self.said.clear();
        self
    }

    /// Puts `style` over these bytes of its line, which are in order.
    pub(super) fn highlight(&mut self, found: &[(Range<usize>, Style)]) {
        if found.is_empty() {
            return;
        }
        let mut spans = Vec::new();
        let mut start = 0;
        for span in std::mem::take(&mut self.line.spans) {
            let end = start + span.content.len();
            let mut at = start;
            let part = |range: Range<usize>, style| {
                let text = span.content[range.start - start..range.end - start].to_owned();
                Span::styled(text, style)
            };
            for (found, style) in found {
                if found.start >= end || found.end <= start {
                    continue;
                }
                let (from, to) = (found.start.max(at), found.end.min(end));
                if from > at {
                    spans.push(part(at..from, span.style));
                }
                spans.push(part(from..to, span.style.patch(*style)));
                at = to;
            }
            if at < end {
                spans.push(part(at..end, span.style));
            }
            start = end;
        }
        self.line.spans = spans;
    }

    /// What a click in this column does.
    pub(super) fn hit(&self, column: usize) -> Option<&Hit> {
        self.clicks
            .iter()
            .find_map(|(columns, hit)| columns.contains(&column).then_some(hit))
    }
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            ..Self::default()
        }
    }
}

/// `text` in one style, which may link somewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
    text: String,
    style: Style,
    url: Option<String>,
}

impl Piece {
    /// Only what a terminal can show of `text` stays in it.
    pub(super) fn new(text: &str, style: Style) -> Self {
        Self {
            text: printable(text).replace('\t', TAB),
            style,
            url: None,
        }
    }

    /// All of `text` stays in it, with stand-ins for what a terminal can't show.
    pub(super) fn exact(text: &str, style: Style) -> Self {
        Self::new(&exact(text), style)
    }

    /// All of `address` like [`exact`](Self::exact) has it, for what something was given as an
    /// address rather than said in a sentence. If all of it is a web address, it is one link,
    /// punctuation and all.
    pub(super) fn address(address: &str, style: Style) -> Self {
        let piece = Self::exact(address, style);
        if !is_url(&piece.text) {
            return piece;
        }
        let url = piece.text.clone();
        Self {
            style: style.patch(LINK),
            ..piece
        }
        .to(&url)
    }

    /// The piece as a link to `url`.
    pub(super) fn to(self, url: &str) -> Self {
        Self {
            url: Some(url.to_owned()),
            ..self
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// Takes the spaces and line breaks off its end.
    pub(super) fn trim_end(&mut self) {
        self.text.truncate(self.text.trim_end().len());
    }
}

/// `pieces` one after the other, as rows at most `width` columns wide. The web addresses in them
/// become links.
pub(super) fn wrapped(pieces: &[Piece], width: usize) -> Vec<Row> {
    let text: String = pieces.iter().map(Piece::text).collect();
    let pieces = with_urls(pieces, &text);
    laid_out(&text, &pieces, width)
}

/// `pieces` like [`wrapped`] has them, but only what is a link already is one.
pub(super) fn wrapped_as_is(pieces: &[Piece], width: usize) -> Vec<Row> {
    let text: String = pieces.iter().map(Piece::text).collect();
    let mut end = 0;
    let placed = pieces.iter().map(|piece| {
        let start = end;
        end += piece.text.len();
        (start..end, (piece.style, piece.url.clone()))
    });
    let placed: Vec<Placed> = placed.collect();
    laid_out(&text, &placed, width)
}

/// `pieces` with the web addresses in them as links of their own. An address ends where the style
/// changes.
pub(super) fn linked(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut joined: Vec<Piece> = Vec::new();
    for piece in pieces {
        match joined.last_mut() {
            Some(last) if last.style == piece.style && last.url == piece.url => {
                last.text.push_str(&piece.text);
            }
            _ => joined.push(piece),
        }
    }
    let linked = joined.iter().flat_map(|piece| {
        let parts = with_urls(std::slice::from_ref(piece), &piece.text).into_iter();
        parts.map(|(at, (style, url))| Piece {
            text: piece.text[at].to_owned(),
            style,
            url,
        })
    });
    linked.collect()
}

/// The rows of `text`, whose styles and links are those of `pieces`.
fn laid_out(text: &str, pieces: &[Placed], width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    // The pieces before this one end before the row.
    let mut first = 0;
    for line in text.split('\n') {
        // Where the row above ended, if it is of the same line.
        let mut ended = None;
        for row in wrap_line(line, width) {
            let after = match ended {
                None => Break::Line,
                Some(ended) if ended < row.start => Break::Blanks(line[ended..row.start].into()),
                Some(_) => Break::Word,
            };
            ended = Some(row.end);
            let row = line_start + row.start..line_start + row.end;
            while pieces.get(first).is_some_and(|(at, _)| at.end <= row.start) {
                first += 1;
            }
            let mut shown = row_of(text, &pieces[first..], row).all_said();
            shown.said[0].after = after;
            rows.push(shown);
        }
        line_start += line.len() + 1;
    }
    rows
}

/// A part of the text, and the style and the link it has there.
type Placed = (Range<usize>, (Style, Option<String>));

/// The row that shows this part of `text`.
fn row_of(text: &str, pieces: &[Placed], row: Range<usize>) -> Row {
    let mut shown = Row::default();
    let mut column = 0;
    for (at, (style, url)) in pieces {
        if at.start >= row.end {
            break;
        }
        let at = at.start.max(row.start)..at.end.min(row.end);
        if at.is_empty() {
            continue;
        }
        let part = &text[at];
        let columns = column..column + part.width();
        column = columns.end;
        let link = url.as_deref().and_then(|url| Link::new(columns, url));
        shown.links.extend(link);
        let span = Span::styled(part.to_owned(), *style);
        shown.line.spans.push(span);
    }
    shown
}

/// Where each of `pieces` is in `text`, which is all of them together. The web addresses in what
/// doesn't link anywhere yet are pieces of their own.
fn with_urls(pieces: &[Piece], text: &str) -> Vec<Placed> {
    let mut urls = urls(text).into_iter().peekable();
    let mut placed: Vec<Placed> = Vec::new();
    let mut end = 0;
    for Piece {
        text: part,
        style,
        url: own,
    } in pieces
    {
        let mut at = end;
        end += part.len();
        // An address may go on in the next piece.
        while let Some(found) = urls.peek().filter(|found| found.start < end) {
            let (from, to) = (found.start.max(at), found.end.min(end));
            let is_whole = found.end <= end;
            if own.is_none() {
                placed.push((at..from, (*style, None)));
                let url = text[found.clone()].to_owned();
                placed.push((from..to, (style.patch(LINK), Some(url))));
                at = to;
            }
            if !is_whole {
                break;
            }
            urls.next();
        }
        placed.push((at..end, (*style, own.clone())));
    }
    placed.retain(|(at, _)| !at.is_empty());
    placed
}

/// `text` in one style, as rows at most `width` columns wide.
pub(super) fn plain(text: &str, style: Style, width: usize) -> Vec<Row> {
    wrapped(&[Piece::new(text, style)], width)
}

/// All of `text` like [`plain`], with stand-ins for what a terminal can't show.
pub(super) fn in_full(text: &str, style: Style, width: usize) -> Vec<Row> {
    wrapped(&[Piece::exact(text, style)], width)
}

/// `text` on one row, with what doesn't fit cut off.
pub(super) fn cut(text: &str, style: Style, width: usize) -> Row {
    let text = one_line(text);
    cut_linked(&text, hyperlink::in_line(&text), style, width)
}

/// [`cut`], for an address as [`Piece::address`] has it.
pub(super) fn cut_address(address: &str, style: Style, width: usize) -> Row {
    let text = one_line(address);
    let links = match Link::new(0..text.width(), &text) {
        Some(link) => vec![link],
        None => hyperlink::in_line(&text),
    };
    cut_linked(&text, links, style, width)
}

/// One line of `text`, which has these `links`, cut off like [`cut`] has it.
pub(super) fn cut_linked(text: &str, links: Vec<Link>, style: Style, width: usize) -> Row {
    let shown = truncate(text, width);
    // The ellipsis isn't part of the address it cuts.
    let whole = shown.trim_end_matches('…').width();
    let links = links.into_iter().map(|link| link.within(whole));
    Row {
        links: links.collect(),
        ..Row::from(Line::from(Span::styled(shown, style)))
    }
    .all_said()
}

/// Where a part of a match is: the row, and the bytes of its line.
pub(super) type Part = (usize, Range<usize>);

/// The matches for `query` in what `rows` say, as the parts that each has. A match can go on where
/// a line wraps, but one that is only the blanks there shows nowhere and doesn't count.
pub(super) fn matches_in(rows: &[Row], query: &str) -> Vec<Vec<Part>> {
    /// A line as it was before it wrapped.
    struct Whole {
        /// The column that it starts in, which tells apart the cells of a table.
        column: usize,
        text: String,
        /// Where each of its parts is in `text`, and where on the screen.
        parts: Vec<(usize, Part)>,
    }
    let mut lines: Vec<Whole> = Vec::new();
    for (at, row) in rows.iter().enumerate() {
        let shown: String = row.line.spans.iter().map(|span| &*span.content).collect();
        for said in &row.said {
            let column = shown[..said.bytes.start].width();
            let goes_on = (said.after != Break::Line)
                .then(|| lines.iter().rposition(|line| line.column == column))
                .flatten();
            let line = goes_on.unwrap_or_else(|| {
                lines.push(Whole {
                    column,
                    text: String::new(),
                    parts: Vec::new(),
                });
                lines.len() - 1
            });
            let line = &mut lines[line];
            if let Break::Blanks(blanks) = &said.after
                && goes_on.is_some()
            {
                line.text.push_str(blanks);
            }
            line.parts.push((line.text.len(), (at, said.bytes.clone())));
            line.text.push_str(&shown[said.bytes.clone()]);
        }
    }
    let matches = lines.iter().flat_map(|line| {
        matches_of(&line.text, query).into_iter().map(|found| {
            let parts = line.parts.iter().filter_map(|(start, (row, bytes))| {
                let from = found.start.max(*start);
                let to = found.end.min(start + bytes.len());
                let within = |at: usize| bytes.start + at - start;
                (from < to).then(|| (*row, within(from)..within(to)))
            });
            parts.collect::<Vec<_>>()
        })
    });
    matches.filter(|parts| !parts.is_empty()).collect()
}

/// `mark` as wide as the gutter.
pub(super) fn gutter_of(mark: Span<'static>) -> Span<'static> {
    Span::styled(gutter(&mark.content).content, mark.style)
}

/// `rows` after a mark in the first one's gutter.
pub(super) fn marked(mark: Span<'static>, rows: Vec<Row>) -> Vec<Row> {
    let blank = Span::raw(" ".repeat(mark.width()));
    let marks = std::iter::once(mark).chain(std::iter::repeat(blank));
    rows.into_iter()
        .zip(marks)
        .map(|(row, mark)| row.after(mark))
        .collect()
}

/// Rows of a Thread log notice with its level gutter mark and style, wrapped to `width`.
pub(super) fn notice(level: NoticeLevel, text: &str, width: usize) -> Vec<Row> {
    let text_width = width.saturating_sub(usize::from(super::GUTTER)).max(1);
    let (mark, style) = match level {
        NoticeLevel::Info => ("i".blue(), Style::new().dim()),
        NoticeLevel::Warning => ("!".yellow().bold(), Style::new().yellow()),
        NoticeLevel::Error => ("✗".red().bold(), Style::new().red()),
    };
    marked(gutter_of(mark), plain(text.trim(), style, text_width))
}

/// A rule across `width` columns that says `label`.
pub(super) fn divider(label: &str, color: Color, width: usize) -> Row {
    let label = truncate(&format!("── {} ", one_line(label)), width);
    let rest = "─".repeat(width.saturating_sub(label.width()));
    Row::from(Line::from(format!("{label}{rest}").fg(color).dim())).framed()
}

/// `rows` in a box that is `width` columns wide, with `title` in its top border at the left and
/// `label` at the right. What `label` does when it is clicked comes with it.
pub(super) fn boxed(
    title: Span<'static>,
    label: Option<(Span<'static>, Option<Hit>)>,
    rows: Vec<Row>,
    border: Style,
    width: usize,
) -> Vec<Row> {
    boxed_with_footer(title, label, &[], rows, border, width)
}

/// Same as [`boxed`], with optional clickable action items in the bottom border.
pub(super) fn boxed_with_footer(
    title: Span<'static>,
    label: Option<(Span<'static>, Option<Hit>)>,
    footer: &[(Span<'static>, Option<Hit>)],
    rows: Vec<Row>,
    border: Style,
    width: usize,
) -> Vec<Row> {
    // A border and a space on each side, and something between them.
    if width < 5 {
        return rows;
    }
    let mut boxed = vec![top_border(title, label, border, width).all_frame()];
    boxed.extend(rows.into_iter().map(|row| {
        let fill = (width - 4).saturating_sub(row.line.width());
        row.framed()
            .after(Span::styled("│ ", border))
            .then(" ".repeat(fill).into())
            .then(Span::styled(" │", border))
    }));
    boxed.push(bottom_border(footer, border, width).all_frame());
    boxed
}

fn bottom_border(footer: &[(Span<'static>, Option<Hit>)], border: Style, width: usize) -> Row {
    let room = width - 2;
    let sep = " · ";
    let content_w: usize = footer.iter().map(|(s, _)| s.width()).sum::<usize>()
        + footer.len().saturating_sub(1) * sep.width();
    if footer.is_empty() || content_w + 3 > room {
        let bottom = format!("╰{}╯", "─".repeat(room));
        return Row::from(Line::from(Span::styled(bottom, border)));
    }
    let mut spans = vec![Span::styled("╰─ ", border)];
    let mut col = 3usize;
    let mut clicks = Vec::new();
    for (idx, (span, hit)) in footer.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(sep, Style::new().dim()));
            col += sep.width();
        }
        let end = col + span.width();
        spans.push(span.clone());
        if let Some(hit) = hit {
            clicks.push((col..end, hit.clone()));
        }
        col = end;
    }
    spans.push(Span::styled(" ", border));
    col += 1;
    let rest = width.saturating_sub(col + 1);
    spans.push(Span::styled("─".repeat(rest), border));
    spans.push(Span::styled("╯", border));
    Row {
        clicks,
        ..Row::from(Line::from(spans))
    }
}

fn top_border(
    mut title: Span<'static>,
    label: Option<(Span<'static>, Option<Hit>)>,
    border: Style,
    width: usize,
) -> Row {
    /// The columns a text in the border takes up besides its own: a dash and two spaces.
    const AROUND: usize = 3;
    let room = width - 2;
    // Where there is no room for both, the title says more.
    let label = label.filter(|(label, _)| title.width() + label.width() + 2 * AROUND <= room);
    title.content = truncate(&title.content, room.saturating_sub(AROUND)).into();

    let mut spans = vec![Span::styled("╭", border)];
    let mut left = room;
    if title.width() > 0 {
        left -= title.width() + AROUND;
        spans.extend([Span::styled("─ ", border), title, " ".into()]);
    }
    let label_width = label
        .as_ref()
        .map_or(0, |(label, _)| label.width() + AROUND);
    spans.push(Span::styled("─".repeat(left - label_width), border));
    let mut clicks = Vec::new();
    if let Some((label, hit)) = label {
        let end = width - 3;
        if let Some(hit) = hit {
            clicks.push((end - label.width()..end, hit));
        }
        spans.extend([" ".into(), label, Span::styled(" ─", border)]);
    }
    spans.push(Span::styled("╮", border));
    Row {
        clicks,
        ..Row::from(Line::from(spans))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use ratatui::style::Modifier;

    /// `rows` as text in which `{…}` says how what follows looks, and `<…>` where it leads.
    pub(in crate::render) fn dump(rows: &[Row]) -> String {
        let rows = rows.iter().map(|row| {
            let mut out = String::new();
            let mut column = 0;
            let mut before = String::new();
            for span in &row.line.spans {
                let style = row.line.style.patch(span.style);
                let mut look: Vec<String> = Vec::new();
                look.extend(style.fg.map(|color| color.to_string().to_lowercase()));
                for (modifier, name) in [
                    (Modifier::BOLD, "bold"),
                    (Modifier::DIM, "dim"),
                    (Modifier::ITALIC, "italic"),
                    (Modifier::UNDERLINED, "underlined"),
                    (Modifier::CROSSED_OUT, "struck"),
                    (Modifier::REVERSED, "reversed"),
                ] {
                    if style.add_modifier.contains(modifier) {
                        look.push(name.to_owned());
                    }
                }
                let look = look.join(" ");
                if look != before {
                    out.push_str(&format!("{{{look}}}"));
                    before = look;
                }
                out.push_str(&span.content);
                column += span.width();
                let ended = row.links.iter().filter(|link| link.columns().end == column);
                for link in ended {
                    out.push_str(&format!("<{}>", link.url()));
                }
            }
            out.trim_end().to_owned()
        });
        rows.collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn wrapped_text_keeps_its_styles_and_links_on_every_row() {
        let bold = Style::new().bold();
        let pieces = [
            Piece::new("See ", Style::new()),
            Piece::new("the docs", bold).to("https://a.dev"),
            Piece::new(" or https://b.dev/", Style::new()),
            Piece::new("long/path.", bold),
        ];
        assert_eq!(
            dump(&wrapped(&pieces, 10)),
            "See {bold}the<https://a.dev>\n\
             {bold}docs<https://a.dev>{} or\n\
             {blue underlined}https://b.<https://b.dev/long/path>\n\
             {blue underlined}dev/<https://b.dev/long/path>{blue bold underlined}long/p<https://b.dev/long/path>\n\
             {blue bold underlined}ath<https://b.dev/long/path>{bold}."
        );
    }

    #[test]
    fn a_box_gives_up_its_label_before_its_title() {
        let boxed = |width| {
            let label = Some(("waiting".into(), Some(Hit::TurnDiff(None))));
            boxed(
                "Approval".into(),
                label,
                plain("ls", Style::new(), 2),
                Style::new(),
                width,
            )
        };
        assert_eq!(
            dump(&boxed(26)),
            "╭─ Approval ─── waiting ─╮\n\
             │ ls                     │\n\
             ╰────────────────────────╯"
        );
        assert_eq!(boxed(26)[0].hit(16), Some(&Hit::TurnDiff(None)));
        assert_eq!(boxed(26)[0].hit(23), None);
        assert_eq!(
            dump(&boxed(12)),
            "╭─ Approv… ╮\n\
             │ ls       │\n\
             ╰──────────╯"
        );
        assert_eq!(boxed(12)[0].hit(9), None);
        assert_eq!(dump(&boxed(4)), "ls");
    }
}
