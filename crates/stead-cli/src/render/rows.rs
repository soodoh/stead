//! Rows of the conversation: styled text, broken into rows with its links.

use std::ops::Range;

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::gutter;
use super::hyperlink::{self, Link};
use crate::app::Hit;
use crate::text::{TAB, exact, is_url, matches_of, one_line, printable, truncate, urls, wrap_line};

/// How a link looks.
pub(super) const LINK: Style = Style::new().fg(Color::Blue).underlined();

/// A row, its links, and what a click on some of its columns does.
#[derive(Clone, Debug, Default)]
pub(crate) struct Row {
    pub(super) line: Line<'static>,
    pub(super) links: Vec<Link>,
    pub(super) click: Option<(Range<usize>, Hit)>,
}

impl Row {
    /// The row with `prefix` before it.
    pub(super) fn after(mut self, prefix: Span<'static>) -> Self {
        let by = prefix.width();
        self.line.spans.insert(0, prefix);
        let shifted = self.links.into_iter().map(|link| link.shifted(by));
        self.links = shifted.collect();
        self.click = self
            .click
            .map(|(columns, hit)| (columns.start + by..columns.end + by, hit));
        self
    }

    /// The row with `span` after it.
    pub(super) fn then(mut self, span: Span<'static>) -> Self {
        self.line.spans.push(span);
        self
    }

    /// The row with `other` after it, on the same line.
    pub(super) fn beside(mut self, other: Self) -> Self {
        let by = self.line.width();
        self.line.spans.extend(other.line.spans);
        let links = other.links.into_iter().map(|link| link.shifted(by));
        self.links.extend(links);
        let click = other.click;
        let click = click.map(|(columns, hit)| (columns.start + by..columns.end + by, hit));
        self.click = self.click.or(click);
        self
    }

    /// The row, which does this when it is clicked.
    pub(super) fn on_click(self, hit: Option<Hit>) -> Self {
        let click = hit.map(|hit| (0..self.line.width(), hit));
        Self { click, ..self }
    }

    /// The row with `style` under the styles of its text.
    pub(super) fn styled(mut self, style: Style) -> Self {
        for span in &mut self.line.spans {
            span.style = style.patch(span.style);
        }
        self
    }

    /// The row with `style` over its matches for `query`.
    pub(super) fn highlighted(mut self, query: &str, style: Style) -> Self {
        let text: String = self.line.spans.iter().map(|span| &*span.content).collect();
        let found = matches_of(&text, query);
        if found.is_empty() {
            return self;
        }
        let mut spans = Vec::new();
        let mut start = 0;
        for span in self.line.spans {
            let end = start + span.content.len();
            let mut at = start;
            let part = |range: Range<usize>, style| {
                let text = span.content[range.start - start..range.end - start].to_owned();
                Span::styled(text, style)
            };
            for found in found.iter().filter(|it| it.start < end && it.end > start) {
                let (from, to) = (found.start.max(at), found.end.min(end));
                if from > at {
                    spans.push(part(at..from, span.style));
                }
                spans.push(part(from..to, span.style.patch(style)));
                at = to;
            }
            if at < end {
                spans.push(part(at..end, span.style));
            }
            start = end;
        }
        self.line.spans = spans;
        self
    }

    /// What a click in this column does.
    pub(super) fn hit(&self, column: usize) -> Option<&Hit> {
        let (columns, hit) = self.click.as_ref()?;
        columns.contains(&column).then_some(hit)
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
        for row in wrap_line(line, width) {
            let row = line_start + row.start..line_start + row.end;
            while pieces.get(first).is_some_and(|(at, _)| at.end <= row.start) {
                first += 1;
            }
            rows.push(row_of(text, &pieces[first..], row));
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

/// A rule across `width` columns that says `label`.
pub(super) fn divider(label: &str, color: Color, width: usize) -> Row {
    let label = truncate(&format!("── {} ", one_line(label)), width);
    let rest = "─".repeat(width.saturating_sub(label.width()));
    Line::from(format!("{label}{rest}").fg(color).dim()).into()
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
    // A border and a space on each side, and something between them.
    if width < 5 {
        return rows;
    }
    let mut boxed = vec![top_border(title, label, border, width)];
    boxed.extend(rows.into_iter().map(|row| {
        let fill = (width - 4).saturating_sub(row.line.width());
        row.after(Span::styled("│ ", border))
            .then(" ".repeat(fill).into())
            .then(Span::styled(" │", border))
    }));
    let bottom = format!("╰{}╯", "─".repeat(width - 2));
    boxed.push(Line::from(Span::styled(bottom, border)).into());
    boxed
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
    let mut click = None;
    if let Some((label, hit)) = label {
        let end = width - 3;
        click = hit.map(|hit| (end - label.width()..end, hit));
        spans.extend([" ".into(), label, Span::styled(" ─", border)]);
    }
    spans.push(Span::styled("╮", border));
    Row {
        click,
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
            let label = Some(("waiting".into(), Some(Hit::TurnDiff)));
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
        assert_eq!(boxed(26)[0].hit(16), Some(&Hit::TurnDiff));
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
