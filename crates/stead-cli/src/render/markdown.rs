//! Markdown in, rows out.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::attachment;
use super::highlight::{Colors, highlight};
use super::rows::{LINK, Piece, Row, cut, linked, marked, wrapped, wrapped_as_is};
use super::streaming;
use crate::opener::{LocalImage, resolve_local_image_path};
use crate::text::{is_typographic_punctuation, is_url, printable, urls};

/// Resolves a non-URL markdown image destination to cached local file metadata.
pub(super) type ImageLookup<'a> = dyn Fn(&str) -> LocalImage + 'a;

/// Text gets no narrower than this, however deep it is in lists and quotes.
const NARROWEST: usize = 10;

/// A table whose columns would be narrower than this becomes one record per row.
const NARROWEST_COLUMN: usize = 10;

/// What is between two columns of a table.
const COLUMN_GAP: &str = " │ ";

/// What of Markdown there is besides its core.
pub(super) const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_STRIKETHROUGH);

/// `text` as rows at most `width` columns wide. If it still `grows`, what more of it could give
/// another look waits, and what is open at its end shows as if it were closed.
pub(super) fn render(text: &str, grows: bool, colors: Colors, width: usize) -> Vec<Row> {
    render_with_images(text, grows, colors, width, None)
}

/// Like [`render`], resolving standalone non-URL markdown images through `images`.
pub(super) fn render_with_images(
    text: &str,
    grows: bool,
    colors: Colors,
    width: usize,
    images: Option<&ImageLookup<'_>>,
) -> Vec<Row> {
    let text = printable(text);
    let text = if grows {
        streaming::closed(streaming::settled(&text).to_owned())
    } else {
        text
    };
    let text = with_literal_urls(text);
    let mut renderer = Renderer::new(colors, width.max(1), images);
    for event in Parser::new_ext(&text, OPTIONS) {
        renderer.event(event);
    }
    renderer.end_text();
    renderer.rows
}

/// A standalone local markdown image reference extracted from markdown text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalImageRef {
    pub(crate) alt: String,
    pub(crate) dest: String,
}

/// Extracts standalone local markdown image references from `text`, skipping web addresses,
/// other URL schemes, images inside tables, and images nested inside links.
pub(crate) fn local_images(text: &str) -> Vec<LocalImageRef> {
    let mut images = Vec::new();
    let mut in_link = 0usize;
    let mut in_table = 0usize;
    let mut image_depth = 0usize;
    let mut current: Option<(String, String)> = None;
    for event in Parser::new_ext(text, OPTIONS) {
        match event {
            Event::Start(Tag::Link { .. }) => in_link += 1,
            Event::End(TagEnd::Link) => in_link = in_link.saturating_sub(1),
            Event::Start(Tag::Table(_)) => in_table += 1,
            Event::End(TagEnd::Table) => in_table = in_table.saturating_sub(1),
            Event::Start(Tag::Image { dest_url, .. }) => {
                image_depth += 1;
                if image_depth == 1
                    && in_link == 0
                    && in_table == 0
                    && resolve_local_image_path("", &dest_url).is_some()
                {
                    current = Some((String::new(), dest_url.to_string()));
                }
            }
            Event::Text(chunk) | Event::Code(chunk) => {
                if let Some((alt, _)) = &mut current {
                    alt.push_str(&chunk);
                }
            }
            Event::SoftBreak => {
                if let Some((alt, _)) = &mut current {
                    alt.push(' ');
                }
            }
            Event::End(TagEnd::Image) => {
                image_depth = image_depth.saturating_sub(1);
                if image_depth == 0
                    && let Some((alt, dest)) = current.take()
                {
                    images.push(LocalImageRef { alt, dest });
                }
            }
            _ => {}
        }
    }
    images
}

/// The characters that can begin or end emphasis.
const MARKERS: [char; 3] = ['_', '*', '~'];

/// `text` with the emphasis markers inside its web addresses escaped. An address that isn't in
/// `<…>` is only text to the parser, which would take the underscores out of `/__init__.py`.
fn with_literal_urls(text: String) -> String {
    let found = urls(&text);
    let has_markers = |at: &Range<usize>| {
        text[at.clone()].contains(MARKERS) || punctuation_after(&text[at.end..]).contains(MARKERS)
    };
    if !found.iter().any(has_markers) {
        return text;
    }
    // Where an escape would show, where an address ends at the latest, and what is emphasized.
    let mut verbatim: Vec<Range<usize>> = Vec::new();
    let mut edges = vec![0, text.len()];
    for url in found {
        let ends = ends_of_address(&text[url.clone()]).into_iter();
        edges.extend(ends.map(|at| url.start + at));
    }
    let mut emphasized: Vec<Range<usize>> = Vec::new();
    for (event, at) in Parser::new_ext(&text, OPTIONS).into_offset_iter() {
        match event {
            Event::Start(
                Tag::CodeBlock(_)
                | Tag::HtmlBlock
                | Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                },
            )
            | Event::Code(_)
            | Event::InlineHtml(_) => verbatim.push(at),
            Event::Start(Tag::TableCell | Tag::Link { .. } | Tag::Image { .. }) => {
                edges.extend([at.start, at.end]);
            }
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {
                // Text without spaces, such as Chinese, can go on right after an address.
                let before = text[..at.start].chars().next_back();
                if before.is_some_and(|c| !c.is_ascii()) {
                    edges.push(at.start);
                }
                emphasized.push(at);
            }
            _ => {}
        }
    }
    edges.sort_unstable();

    // Where the markers to escape are, in order.
    let mut escaped: Vec<usize> = Vec::new();
    for edges in edges.windows(2) {
        let (from, to) = (edges[0], edges[1]);
        for url in urls(&text[from..to]) {
            let (start, end) = (from + url.start, from + url.end);
            if verbatim.iter().any(|it| it.start < end && start < it.end) {
                continue;
            }
            // What a marker in an address before this one opens isn't emphasis.
            let around = emphasized.iter().filter(|it| it.start < start);
            let around = around.filter(|it| escaped.binary_search(&it.start).is_err());
            let around: Vec<_> = around.cloned().collect();
            let stars = end..end + punctuation_after(&text[end..to]).len();
            let end = end_in_emphasis(&text, start..end, &around);
            let markers = text[start..end].match_indices(MARKERS);
            escaped.extend(markers.map(|(at, _)| start + at));
            escaped.extend(stars_of_address(&text, stars, &around));
        }
    }

    let mut out = String::with_capacity(text.len() + escaped.len());
    let mut done = 0;
    for at in escaped {
        // One that is escaped already stays so.
        if !text[..at].ends_with('\\') {
            out.push_str(&text[done..at]);
            out.push('\\');
            done = at;
        }
    }
    out.push_str(&text[done..]);
    out
}

/// The ASCII punctuation that `text` starts with and that [`urls`] leaves out at the end of an
/// address.
fn punctuation_after(text: &str) -> &str {
    let rest = text.trim_start_matches(|c| ".,;:!?'*)]".contains(c));
    &text[..text.len() - rest.len()]
}

/// Where in `url` the text around an address can go on, though [`urls`] doesn't end it there: at a
/// bracket that closes one before the address, and at the punctuation of a sentence that
/// addresses hardly ever have in them.
fn ends_of_address(url: &str) -> Vec<usize> {
    let (mut round, mut square) = (0_usize, 0_usize);
    let mut ends = Vec::new();
    for (at, c) in url.char_indices() {
        // Without a space in between, another address can follow.
        if url[at..].starts_with("http://") || url[at..].starts_with("https://") {
            (round, square) = (0, 0);
        }
        let open = match c {
            '(' | ')' => &mut round,
            '[' | ']' => &mut square,
            c if is_typographic_punctuation(c) => {
                ends.push(at);
                continue;
            }
            _ => continue,
        };
        if matches!(c, '(' | '[') {
            *open += 1;
        } else if *open > 0 {
            *open -= 1;
        } else {
            ends.push(at);
        }
    }
    ends
}

/// The stars that are part of an address, such as `https://a.dev/*`, in the `punctuation` that
/// [`urls`] left out at its end. `around` is the emphasized text that starts before the address.
fn stars_of_address(
    text: &str,
    punctuation: Range<usize>,
    around: &[Range<usize>],
) -> impl Iterator<Item = usize> {
    let all = &text[punctuation.clone()];
    // After a comma, the last ones begin what follows, as in `https://a.dev:**`x`**`.
    let before_last = all.trim_end_matches('*');
    let own = if before_last.ends_with([',', ';', ':', '!', '?', '\'', ')', ']']) {
        before_last
    } else {
        all
    };
    let stars = own.match_indices('*');
    let stars = stars.map(move |(at, _)| punctuation.start + at);
    stars.filter(move |at| {
        let closes = |it: &Range<usize>| {
            it.end > *at && text[*at..it.end].chars().all(|c| MARKERS.contains(&c))
        };
        !around.iter().any(closes)
    })
}

/// Where the address at `url` ends if it is the last thing in emphasized text, whose closing
/// markers aren't part of it. `around` is the emphasized text that starts before it.
fn end_in_emphasis(text: &str, url: Range<usize>, around: &[Range<usize>]) -> usize {
    let mut end = url.end;
    // The innermost ends first.
    for span in around.iter().rev() {
        if span.end <= url.start || span.end > end {
            continue;
        }
        let marker = text[..span.end].chars().next_back().unwrap_or_default();
        // An underscore that closes in the middle of an address is a part of it all the same.
        if marker != '_' || text[span.end..end].chars().all(|it| it == marker) {
            let inside = text[..span.end].trim_end_matches(marker).len();
            end = inside.max(url.start);
        }
    }
    end
}

/// What every row of a list's item or of a quote starts with.
struct Prefix {
    /// What the first row has instead, until it is drawn.
    first: Option<Span<'static>>,
    rest: Span<'static>,
}

struct Renderer<'a> {
    colors: Colors,
    width: usize,
    images: Option<&'a ImageLookup<'a>>,
    rows: Vec<Row>,
    prefixes: Vec<Prefix>,
    /// Whether a blank row comes before the next block.
    gap: bool,
    /// Whether a standalone local image row was just emitted, so trailing break space is trimmed.
    after_image: bool,
    /// The text of the paragraph, heading, table cell or list item so far.
    text: Vec<Piece>,
    /// The style of what comes next, after those it goes back to.
    styles: Vec<Style>,
    /// The addresses of the links that what comes next is in, and where their text starts.
    links: Vec<(String, usize)>,
    /// The number of the next item of each open list, if it has numbers.
    lists: Vec<Option<u64>>,
    /// The language and the text of the open code block.
    code: Option<(String, String)>,
    /// The rows of the open table, the first of which is its head.
    table: Vec<Vec<Vec<Piece>>>,
}

impl<'a> Renderer<'a> {
    fn new(colors: Colors, width: usize, images: Option<&'a ImageLookup<'a>>) -> Self {
        Self {
            colors,
            width,
            images,
            rows: Vec::new(),
            prefixes: Vec::new(),
            gap: false,
            after_image: false,
            text: Vec::new(),
            styles: vec![Style::new()],
            links: Vec::new(),
            lists: Vec::new(),
            code: None,
            table: Vec::new(),
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => match &mut self.code {
                Some((_, code)) => code.push_str(&text),
                None => self.push(&text, self.style()),
            },
            Event::Code(text) => self.push(&text, self.style().fg(Color::Yellow)),
            // There are no pages here, so HTML shows as it was written.
            Event::Html(text) | Event::InlineHtml(text) => self.push(&text, self.style()),
            Event::SoftBreak => {
                if !self.after_image {
                    self.push(" ", self.style());
                }
            }
            Event::HardBreak => self.push("\n", self.style()),
            Event::Rule => {
                self.start_block();
                let rule = "─".repeat(self.room());
                self.add(vec![Line::from(rule.dim()).into()]);
                self.gap = true;
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "☑ ".green() } else { "☐ ".dim() };
                self.push(&mark.content, mark.style);
            }
            // Their options are off, so they are text.
            Event::InlineMath(_) | Event::DisplayMath(_) | Event::FootnoteReference(_) => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.start_block(),
            Tag::Heading { level, .. } => {
                self.start_block();
                let style = self.style().bold();
                self.styles.push(match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => style.underlined(),
                    _ => style,
                });
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                let bar = "▎ ".dim();
                self.indent(bar.clone(), bar);
                self.styles.push(self.style().italic());
            }
            Tag::CodeBlock(kind) => {
                self.start_block();
                let language = match &kind {
                    // What follows the language is for other programs.
                    CodeBlockKind::Fenced(info) => info.split([' ', ',', '{']).next(),
                    CodeBlockKind::Indented => None,
                };
                let language = language.unwrap_or_default().to_owned();
                self.code = Some((language, String::new()));
            }
            Tag::List(first) => {
                // In an item, the list follows the item's text.
                if self.lists.is_empty() {
                    self.start_block();
                } else {
                    self.end_text();
                }
                self.lists.push(first);
            }
            Tag::Item => {
                let number = self.lists.last_mut().and_then(Option::as_mut);
                let mark = match number {
                    Some(number) => {
                        let mark = format!("{number}. ");
                        *number = number.saturating_add(1);
                        mark
                    }
                    None => "• ".to_owned(),
                };
                self.flush_gap();
                let blank = " ".repeat(mark.width()).into();
                self.indent(mark.cyan(), blank);
            }
            Tag::Table(_) => self.start_block(),
            Tag::TableHead => {
                self.table.push(Vec::new());
                self.styles.push(self.style().bold());
            }
            Tag::TableRow => self.table.push(Vec::new()),
            Tag::Emphasis => self.styles.push(self.style().italic()),
            Tag::Strong => self.styles.push(self.style().bold()),
            Tag::Strikethrough => self.styles.push(self.style().crossed_out()),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                let style = if is_url(&dest_url) {
                    self.style().patch(LINK)
                } else {
                    self.style()
                };
                self.links.push((dest_url.to_string(), self.text.len()));
                self.styles.push(style);
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => {
                self.end_text();
                self.gap = true;
            }
            TagEnd::Heading(_) => {
                self.end_text();
                self.styles.pop();
                self.gap = true;
            }
            TagEnd::BlockQuote(_) => {
                self.end_text();
                self.styles.pop();
                self.prefixes.pop();
                self.gap = true;
            }
            TagEnd::CodeBlock => {
                if let Some((language, code)) = self.code.take() {
                    self.add_code(&language, &code);
                }
                self.gap = true;
            }
            TagEnd::List(_) => {
                self.lists.pop();
                // After an inner list, the outer one goes on as it was.
                self.gap |= self.lists.is_empty();
            }
            TagEnd::Item => {
                self.end_text();
                // An item without anything in it still has its mark.
                let is_drawn = self.prefixes.last().is_none_or(|it| it.first.is_none());
                if !is_drawn {
                    self.add(vec![Row::default()]);
                }
                self.prefixes.pop();
            }
            TagEnd::Table => {
                let table = std::mem::take(&mut self.table);
                let rows = lay_out(&table, self.room());
                self.add(rows);
                self.gap = true;
            }
            TagEnd::TableHead => {
                self.styles.pop();
            }
            TagEnd::TableCell => {
                let cell = linked(std::mem::take(&mut self.text));
                if let Some(row) = self.table.last_mut() {
                    row.push(cell);
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                self.end_link();
            }
            TagEnd::Image => {
                self.styles.pop();
                if !self.end_local_image() {
                    self.end_link();
                }
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push(&mut self, text: &str, style: Style) {
        let text = if self.after_image && self.text.is_empty() && self.links.is_empty() {
            self.after_image = false;
            text.trim_start_matches(' ')
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        let piece = Piece::new(text, style);
        // An image in a link leads where the link does.
        self.text.push(match self.links.first() {
            Some((url, _)) => piece.to(url),
            None => piece,
        });
    }

    /// Renders a standalone local markdown image as its own one-line row when an image lookup is
    /// available and we are not inside a table cell. Non-local schemes stay inline links/text.
    fn end_local_image(&mut self) -> bool {
        let Some(lookup) = self.images else {
            return false;
        };
        if !self.table.is_empty() || self.links.len() != 1 {
            return false;
        }
        if resolve_local_image_path("", &self.links[0].0).is_none() {
            return false;
        }
        let Some((dest, start)) = self.links.pop() else {
            return false;
        };
        let alt: String = self
            .text
            .drain(start..)
            .map(|piece| piece.text().to_owned())
            .collect();
        self.end_text();
        let image = lookup(&dest);
        let row = attachment::local_image_row(&alt, &dest, &image, self.room());
        self.add(vec![row]);
        self.after_image = true;
        true
    }

    /// Ends a link. A terminal can only open a web address, so any other shows after the text,
    /// unless the text says it already.
    fn end_link(&mut self) {
        let Some((url, start)) = self.links.pop() else {
            return;
        };
        let text: String = self.text[start..].iter().map(Piece::text).collect();
        let outer = self.links.first().map(|(url, _)| url.clone());
        if text.is_empty() {
            let style = if is_url(&url) { LINK } else { Style::new() };
            let style = self.style().patch(style);
            let to = outer.as_deref().unwrap_or(&url);
            self.text.push(Piece::new(&url, style).to(to));
        } else if outer.is_none()
            && !is_url(&url)
            && !url.starts_with('#')
            && !url.contains(&text)
            && !text.contains(&url)
        {
            let style = self.style().dim();
            self.text.push(Piece::new(&format!(" ({url})"), style));
        }
    }

    /// Begins a block, after a blank row if it follows another.
    fn start_block(&mut self) {
        self.after_image = false;
        self.end_text();
        self.flush_gap();
    }

    fn flush_gap(&mut self) {
        if std::mem::take(&mut self.gap) {
            // The mark of an item is for its first row with something on it.
            let marks: Vec<_> = self.prefixes.iter_mut().map(|it| it.first.take()).collect();
            self.add(vec![Row::default()]);
            for (prefix, first) in self.prefixes.iter_mut().zip(marks) {
                prefix.first = first;
            }
        }
    }

    /// Adds the text so far, if there is any.
    fn end_text(&mut self) {
        let mut text = std::mem::take(&mut self.text);
        // HTML ends with a line break.
        if let Some(last) = text.last_mut() {
            last.trim_end();
        }
        if text.iter().any(|piece| !piece.text().is_empty()) {
            self.after_image = false;
            let rows = wrapped_as_is(&linked(text), self.room());
            self.add(rows);
            self.gap = false;
        }
    }

    /// Goes one level into a list or a quote.
    fn indent(&mut self, first: Span<'static>, rest: Span<'static>) {
        self.prefixes.push(Prefix {
            first: Some(first),
            rest,
        });
    }

    /// How many of the prefixes there is room for, and how wide they are.
    fn prefixes(&self) -> (usize, usize) {
        let mut used = 0;
        let shown = self.prefixes.iter().take_while(|prefix| {
            let wide = used + prefix.rest.width();
            let fits = wide + NARROWEST <= self.width;
            if fits {
                used = wide;
            }
            fits
        });
        (shown.count(), used)
    }

    /// How wide a row can be.
    fn room(&self) -> usize {
        self.width - self.prefixes().1
    }

    /// Adds rows of at most [`room`](Self::room) columns.
    fn add(&mut self, rows: Vec<Row>) {
        let shown = self.prefixes().0;
        for mut row in rows {
            for (at, prefix) in self.prefixes.iter_mut().enumerate().rev() {
                let first = prefix.first.take();
                if at < shown {
                    row = row.after(first.unwrap_or_else(|| prefix.rest.clone()));
                }
            }
            self.rows.push(row);
        }
    }

    fn add_code(&mut self, language: &str, code: &str) {
        let width = self.room().saturating_sub(2).max(1);
        let mut rows = Vec::new();
        if !language.is_empty() {
            let label = cut(language, Style::new().dim(), width);
            rows.push(label.after("│ ".dim()).all_frame());
        }
        for line in highlight(language, code, self.colors) {
            let line = wrapped(&line, width).into_iter().enumerate();
            rows.extend(line.map(|(at, row)| {
                // The rest of a line that is too long isn't a line of the code.
                let side = if at == 0 { "│ ".dim() } else { "┆ ".dim() };
                row.framed().after(side)
            }));
        }
        self.add(rows);
    }
}

/// A table in `width` columns. Where it doesn't fit, its widest columns wrap.
fn lay_out(table: &[Vec<Vec<Piece>>], width: usize) -> Vec<Row> {
    let cell_width = |cell: &Vec<Piece>| -> usize { cell.iter().map(|it| it.text().width()).sum() };
    let Some(head) = table.first().filter(|head| !head.is_empty()) else {
        return Vec::new();
    };
    let mut columns: Vec<usize> = (0..head.len())
        .map(|at| {
            let cells = table.iter().filter_map(|row| row.get(at));
            cells.map(cell_width).max().unwrap_or(0).max(1)
        })
        .collect();
    let room = width.saturating_sub(COLUMN_GAP.width() * (columns.len() - 1));
    let mut wraps = false;
    while columns.iter().sum::<usize>() > room {
        wraps = true;
        match columns.iter_mut().max() {
            Some(widest) if *widest > NARROWEST_COLUMN => *widest -= 1,
            _ => return records(table, width),
        }
    }

    let mut rows = Vec::new();
    let rule = || {
        let columns: Vec<_> = columns.iter().map(|width| "─".repeat(*width)).collect();
        Row::from(Line::from(columns.join("─┼─").dim()))
    };
    for (at, row) in table.iter().enumerate() {
        // Between rows of several lines, it takes a rule to see where one ends.
        if at == 1 || wraps && at > 1 {
            rows.push(rule());
        }
        rows.extend(table_row(row, &columns));
    }
    rows
}

/// A row of a table whose columns are this wide.
fn table_row(cells: &[Vec<Piece>], columns: &[usize]) -> Vec<Row> {
    let cells = columns.iter().enumerate().map(|(at, width)| {
        let cell = cells.get(at).map_or(&[][..], Vec::as_slice);
        wrapped_as_is(cell, *width)
    });
    let cells: Vec<Vec<Row>> = cells.collect();
    let height = cells.iter().map(Vec::len).max().unwrap_or(0);
    let row = |at: usize| {
        let mut row = Row::default();
        for (column, (cell, width)) in cells.iter().zip(columns).enumerate() {
            let cell = cell.get(at).cloned().unwrap_or_default();
            let fill = " ".repeat(width.saturating_sub(cell.line.width()));
            if column > 0 {
                row = row.then(COLUMN_GAP.dim());
            }
            row = row.beside(cell).then(fill.into());
        }
        row
    };
    (0..height).map(row).collect()
}

/// A table with too many columns for `width`, as its rows below each other: the first cell of
/// each, and then every other one after the name of its column.
fn records(table: &[Vec<Vec<Piece>>], width: usize) -> Vec<Row> {
    let (head, body) = table.split_first().expect("a table has a head");
    if body.is_empty() {
        return head
            .iter()
            .flat_map(|cell| wrapped_as_is(cell, width))
            .collect();
    }
    let mut rows = Vec::new();
    for (at, record) in body.iter().enumerate() {
        if at > 0 {
            rows.push(Row::default());
        }
        for (column, (name, cell)) in head.iter().zip(record).enumerate() {
            if column == 0 {
                let bold = Style::new().bold();
                let title = wrapped_as_is(cell, width).into_iter();
                rows.extend(title.map(|row| row.styled(bold)));
                continue;
            }
            let name = name
                .iter()
                .map(|it| Piece::new(it.text(), Style::new().dim()));
            let separator = Piece::new(": ", Style::new().dim());
            let pieces: Vec<_> = name
                .chain([separator])
                .chain(cell.iter().cloned())
                .collect();
            let field = wrapped_as_is(&pieces, width.saturating_sub(2).max(1));
            rows.extend(marked("  ".into(), field));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::render;
    use crate::render::highlight::Colors;
    use crate::render::rows::tests::dump;

    fn shown(text: &str, width: usize) -> String {
        dump(&render(text, false, Colors::On, width))
    }

    /// What shows while more of `text` is to come.
    fn so_far(text: &str) -> String {
        dump(&render(text, true, Colors::On, 60))
    }

    #[test]
    fn text_has_the_look_of_its_markdown() {
        let text = "# Title with `code`\n\nA *b* **c** ~~d~~ `e` and\na soft break.  \nHard.\n\n### Three\ntext\n\n---\nend";
        insta::assert_snapshot!(shown(text, 40), @r"
        {bold underlined}Title with {yellow bold underlined}code

        A {italic}b{} {bold}c{} {struck}d{} {yellow}e{} and a soft break.
        Hard.

        {bold}Three

        text

        {dim}────────────────────────────────────────

        end
        ");
    }

    #[test]
    fn lists_and_quotes_nest_and_wrap_under_their_marks() {
        let text = "- one two three four five\n- two\n  - inner `x`\n  - inner 2\n- three\n\n1. a\n\n   more\n\n2. b\n\n> quoted *text* that wraps around\n> - x\n\n- [x] done\n- [ ] open\n\n9. nine\n10. ten";
        insta::assert_snapshot!(shown(text, 20), @r"
        {cyan}• {}one two three four
          five
        {cyan}• {}two
          {cyan}• {}inner {yellow}x
          {cyan}• {}inner 2
        {cyan}• {}three

        {cyan}1. {}a

           more

        {cyan}2. {}b

        {dim}▎ {italic}quoted text that
        {dim}▎ {italic}wraps around
        {dim}▎
        {dim}▎ {cyan}• {italic}x

        {cyan}• {green}☑ {}done
        {cyan}• {dim}☐ {}open

        {cyan}9. {}nine
        {cyan}10. {}ten
        ");
    }

    #[test]
    fn web_addresses_are_links_and_other_targets_show() {
        let text = "See [the docs](https://a.dev), <https://b.dev>, https://c.dev/x_y_z. And [app.rs](/work/src/app.rs), [here](docs/x.md) ![shot](https://d.dev/e.png) [a](#b) `https://e.dev` ![](https://f.dev)";
        insta::assert_snapshot!(shown(text, 40), @r"
        See {blue underlined}the docs<https://a.dev>{}, {blue underlined}https://b.dev<https://b.dev>{},
        {blue underlined}https://c.dev/x_y_z<https://c.dev/x_y_z>{}. And app.rs, here
        {dim}(docs/x.md){} {blue underlined}shot<https://d.dev/e.png>{} a {blue underlined}https://e.dev<https://e.dev>
        {blue underlined}https://f.dev<https://f.dev>
        ");
    }

    #[test]
    fn a_bare_address_keeps_its_underscores_and_stars() {
        let text = "See https://a.dev/json/__init__.py, https://a.dev/_next_/x and\n\
                    https://a.dev/*x*/~y~/z. [https://b.dev/_c_/d](https://b.dev/_c_/d)\n\
                    <https://b.dev/_e_/f> `https://b.dev/_g_/h` https://b.dev/\\_i_/j _k_\n\n\
                    ```\nhttps://c.dev/_l_/m\n```\n\n\
                    |A|B|\n|---|---|\n|https://d.dev/_n_/|*o*|";
        insta::assert_snapshot!(shown(text, 60), @r"
        See {blue underlined}https://a.dev/json/__init__.py<https://a.dev/json/__init__.py>{}, {blue underlined}https://a.dev/_next_/x<https://a.dev/_next_/x>
        and {blue underlined}https://a.dev/*x*/~y~/z<https://a.dev/*x*/~y~/z>{}. {blue underlined}https://b.dev/_c_/d<https://b.dev/_c_/d>
        {blue underlined}https://b.dev/_e_/f<https://b.dev/_e_/f>{} {blue underlined}https://b.dev/_g_/h<https://b.dev/_g_/h>{} {blue underlined}https://b.dev/_i_/j<https://b.dev/_i_/j>
        {italic}k

        {dim}│ {blue underlined}https://c.dev/_l_/m<https://c.dev/_l_/m>

        {bold}A{}                 {dim} │ {bold}B{}
        {dim}───────────────────┼──
        {blue underlined}https://d.dev/_n_/<https://d.dev/_n_/>{}<https://d.dev/_n_/>{dim} │ {italic}o{}
        ");
    }

    #[test]
    fn an_address_ends_before_the_markers_around_it() {
        let text = "**https://a.dev/_x_/y** _see https://b.dev/__init__.py_, \
                    ~~https://c.dev/_z_/~~ **https://d.dev**, not __*https://e.dev/_*__ \
                    **https://f.dev**foo";
        insta::assert_snapshot!(shown(text, 60), @r"
        {blue bold underlined}https://a.dev/_x_/y<https://a.dev/_x_/y>{} {italic}see {blue italic underlined}https://b.dev/__init__.py<https://b.dev/__init__.py>{},
        {blue underlined struck}https://c.dev/_z_/<https://c.dev/_z_/>{} {blue bold underlined}https://d.dev<https://d.dev>{}, not {blue bold italic underlined}https://e.dev/_<https://e.dev/_>
        {blue bold underlined}https://f.dev<https://f.dev>{}foo
        ");
    }

    #[test]
    fn emphasis_after_an_address_is_not_part_of_it() {
        let text = "See [the guide](https://a.dev/g)—*especially* this\n\n\
                    请看[文档](https://a.dev/x)和**重要**说明\n\n\
                    [v1](https://a.dev/v1)→**[v2](https://a.dev/v2)**\n\n\
                    https://a.dev/x，**重要**说明，https://a.dev/_y_/z\n\n\
                    https://a.dev/_x_/y和**重要**说明，(https://a.dev/x)**b**\n\n\
                    https://a.dev/x:**`c`** ![i](https://a.dev/i)*d*";
        insta::assert_snapshot!(shown(text, 60), @r"
        See {blue underlined}the guide<https://a.dev/g>{}—{italic}especially{} this

        请看{blue underlined}文档<https://a.dev/x>{}和{bold}重要{}说明

        {blue underlined}v1<https://a.dev/v1>{}→{blue bold underlined}v2<https://a.dev/v2>

        {blue underlined}https://a.dev/x<https://a.dev/x>{}，{bold}重要{}说明，{blue underlined}https://a.dev/_y_/z<https://a.dev/_y_/z>

        {blue underlined}https://a.dev/_x_/y和<https://a.dev/_x_/y和>{bold}重要{}说明，({blue underlined}https://a.dev/x<https://a.dev/x>{}){bold}b

        {blue underlined}https://a.dev/x<https://a.dev/x>{}:{yellow bold}c{} {blue underlined}i<https://a.dev/i>{italic}d
        ");
    }

    #[test]
    fn a_link_keeps_the_cjk_punctuation_of_its_destination() {
        let text = "[wiki](https://a.dev/東京（区）) <https://a.dev/a。b>";
        insta::assert_snapshot!(shown(text, 60), @"{blue underlined}wiki<https://a.dev/東京（区）>{} {blue underlined}https://a.dev/a。b<https://a.dev/a。b>");
    }

    #[test]
    fn an_address_keeps_the_stars_at_its_end() {
        let text = "Allow https://a.dev/*, https://b.dev/*.\n\n\
                    **Allow https://a.dev/*, https://b.dev/*.** *Not https://c.dev/x.*\n\n\
                    \"https://a.dev/*\", \"https://b.dev/x.*\" [https://c.dev/*](https://c.dev), *d*\n\n\
                    ***https://a.dev/x***, **_https://b.dev/y_**";
        insta::assert_snapshot!(shown(text, 70), @r#"
        Allow {blue underlined}https://a.dev/<https://a.dev/>{}*, {blue underlined}https://b.dev/<https://b.dev/>{}*.

        {bold}Allow {blue bold underlined}https://a.dev/<https://a.dev/>{bold}*, {blue bold underlined}https://b.dev/<https://b.dev/>{bold}*.{} {italic}Not {blue italic underlined}https://c.dev/x<https://c.dev/x>{italic}.

        "{blue underlined}https://a.dev/<https://a.dev/>{}*", "{blue underlined}https://b.dev/x<https://b.dev/x>{}.*" {blue underlined}https://c.dev/*<https://c.dev>{}, {italic}d

        {blue bold italic underlined}https://a.dev/x<https://a.dev/x>{}, {blue bold italic underlined}https://b.dev/y<https://b.dev/y>
        "#);
    }

    #[test]
    fn an_image_in_a_link_leads_where_the_link_does() {
        let text = "[![CI](https://x.dev/badge.svg)](https://x.dev/actions) \
                    [![](badge.svg)](https://x.dev) ![CI](badge.svg)";
        insta::assert_snapshot!(shown(text, 60), @r"{blue underlined}CI<https://x.dev/actions>{} {blue underlined}badge.svg<https://x.dev>{} CI{dim} (badge.svg)");
    }

    #[test]
    fn code_blocks_are_coloured_and_their_long_lines_wrap() {
        let text = "Run:\n\n```rust,ignore\nfn main() {\n    println!(\"a long string that wraps\");\n}\n```\n- item\n  ```\n  plain\n  ```\n- next\n\nAnd:\n\n    indented";
        insta::assert_snapshot!(shown(text, 30), @r#"
        Run:

        {dim}│ rust
        {dim}│ {magenta}fn{} {blue}main{}() {
        {dim}│ {}    {blue}println!{}({green}"a long string
        {dim}┆ {green}that wraps"{});
        {dim}│ {}}

        {cyan}• {}item
          {dim}│ {}plain

        {cyan}• {}next

        And:

        {dim}│ {}indented
        "#);
    }

    #[test]
    fn the_label_of_a_code_block_stays_on_its_row() {
        let text = "```crates/stead-cli/src/lib.rs\nx\n```";
        insta::assert_snapshot!(shown(text, 20), @r"
        {dim}│ crates/stead-cli/…
        {dim}│ {}x
        ");
    }

    #[test]
    fn a_table_that_fits_has_columns() {
        let text = "| Name | What |\n|---|---:|\n| `a` | one |\n| b | [two](https://t.dev) |";
        insta::assert_snapshot!(shown(text, 40), @r"
        {bold}Name{}{dim} │ {bold}What{}
        {dim}─────┼─────
        {yellow}a{}   {dim} │ {}one
        b   {dim} │ {blue underlined}two<https://t.dev>{}
        ");
    }

    #[test]
    fn a_table_that_does_not_fit_wraps_its_widest_columns() {
        let text =
            "| Name | What it is for |\n|---|---|\n| a | one two three four five |\n| b | short |";
        insta::assert_snapshot!(shown(text, 24), @r"
        {bold}Name{}{dim} │ {bold}What it is for{}
        {dim}─────┼──────────────────
        a   {dim} │ {}one two three
            {dim} │ {}four five
        {dim}─────┼──────────────────
        b   {dim} │ {}short
        ");
    }

    #[test]
    fn a_table_with_too_many_columns_shows_a_record_per_row() {
        let text = "| Name | What it is for | Third |\n|---|---|---|\n| a | one two three four five | x |\n| b | short | y z |";
        insta::assert_snapshot!(shown(text, 24), @r"
        {bold}a
          {dim}What it is for: {}one
          two three four five
          {dim}Third: {}x

        {bold}b
          {dim}What it is for: {}short
          {dim}Third: {}y z
        ");
    }

    #[test]
    fn html_and_maths_show_as_their_source() {
        let text = "<details>\n<summary>S</summary>\n\nx <b>y</b>\n</details>\n\n$x^2$";
        insta::assert_snapshot!(shown(text, 30), @r"
        <details>
        <summary>S</summary>

        x <b>y</b>

        </details>

        $x^2$
        ");
    }

    #[test]
    fn an_empty_item_keeps_its_mark() {
        let text = "- \n- a\n\n  b\n- c";
        insta::assert_snapshot!(shown(text, 20), @r"
        {cyan}•
        {cyan}• {}a

          b

        {cyan}• {}c
        ");
    }

    #[test]
    fn deep_nesting_leaves_room_for_text() {
        let text = "> > > > > > > > > > deep down below";
        insta::assert_snapshot!(shown(text, 20), @r"
        {dim}▎ ▎ ▎ ▎ ▎ {italic}deep down
        {dim}▎ ▎ ▎ ▎ ▎ {italic}below
        ");
    }

    #[test]
    fn a_line_that_is_only_a_marker_so_far_does_not_show() {
        for marker in [
            "#", "### ", "-", "- ", "* ", "1.", "12) ", "> ", "> - ", "- [", "- [ ", "- [ ] ",
            "- [x] ", "--", "***", "`", "```", "~~~", "| ", "| a ", "=",
        ] {
            assert_eq!(so_far(&format!("Intro\n{marker}")), "Intro", "{marker:?}");
            assert_eq!(so_far(marker), "", "{marker:?}");
        }
        for (text, shown) in [
            ("Intro\n42 ", "Intro 42"),
            ("Intro\n\n- a", "Intro\n\n{cyan}• {}a"),
            ("```\na | b", "{dim}│ {}a | b"),
            ("```\n| b", "{dim}│ {}| b"),
            ("a | b", "a | b"),
        ] {
            assert_eq!(so_far(text), shown, "{text:?}");
        }
    }

    #[test]
    fn what_is_not_closed_yet_looks_as_if_it_were() {
        for (text, shown) in [
            ("See **bold text", "See {bold}bold text"),
            ("See **bold ", "See {bold}bold"),
            ("See **bold\ntext\n", "See {bold}bold text"),
            ("**`a` and `b", "{yellow bold}a{bold} and {yellow bold}b"),
            ("# See **it", "{bold underlined}See it"),
            ("- **a**\n- **b", "{cyan}• {bold}a\n{cyan}• {bold}b"),
            ("Run `cargo test", "Run {yellow}cargo test"),
            ("Run `a **b** ", "Run {yellow}a **b**"),
            ("In `a **b` and **it", "In {yellow}a **b{} and {bold}it"),
            (
                "At https://a.dev/_x/y **it",
                "At {blue underlined}https://a.dev/_x/y<https://a.dev/_x/y>{} {bold}it",
            ),
            // An address in it stays as it is.
            (
                "Run `curl https://a.dev/foo_bar",
                "Run {yellow}curl {blue underlined}https://a.dev/foo_bar<https://a.dev/foo_bar>",
            ),
            (
                "See **https://a.dev/_x/y",
                "See {blue bold underlined}https://a.dev/_x/y<https://a.dev/_x/y>",
            ),
            (
                "At https://a.dev/**x and",
                "At {blue underlined}https://a.dev/**x<https://a.dev/**x>{} and",
            ),
            // Nothing is in it yet.
            ("See **", "See"),
            ("See `", "See"),
        ] {
            assert_eq!(so_far(text), shown, "{text:?}");
        }
    }

    #[test]
    fn a_marker_that_opens_nothing_stays_as_it_is() {
        for text in [
            "2 ** 3 is",
            "2 *",
            "a**b is",
            "in *.rs files",
            "a _private one",
            "in **/*.rs files",
            r"\**a is",
            "- 2**3\n- b",
            "**a\n\nb",
        ] {
            assert_eq!(so_far(&format!("{text} ")), shown(text, 60), "{text:?}");
        }
        let code = "```\nf(a)[b](**c";
        assert_eq!(so_far(code), shown(code, 60));
    }

    #[test]
    fn a_table_gets_its_rows_once_they_are_complete() {
        let table = "Intro\n\n| Name | What |\n| --- | --- |\n| one | two |\n| three | four |\n";
        let mut steps: Vec<String> = Vec::new();
        for (end, _) in table.char_indices() {
            steps.push(so_far(&table[..end]));
        }
        steps.push(so_far(table));
        steps.dedup();
        let whole = "Intro\n\n| Name | What |\n| --- | --- |\n| one | two |\n";
        let expected = [shown("Intro", 60), shown(whole, 60), shown(table, 60)];
        assert_eq!(steps[steps.len() - 3..], expected);
        // Before those, only the letters of the first word.
        assert_eq!(steps.len(), 3 + "Intro".len());
        let quoted = "> | a | b |\n> | - | - |\n> | c | d |\n";
        assert_eq!(so_far(&format!("{quoted}> | e")), shown(quoted, 60));
    }

    #[test]
    fn a_row_that_does_not_start_with_a_bar_waits_too() {
        let head = "Name | What\n--- | ---\n";
        let table = format!("{head}one | two\nthree | four\n");
        let mut steps: Vec<String> = Vec::new();
        for (end, _) in table.char_indices().chain([(table.len(), ' ')]) {
            steps.push(so_far(&table[..end]));
        }
        steps.dedup();
        let whole = shown(&format!("{head}one | two\n"), 60);
        let line = "Name | What".to_owned();
        let expected = [line, whole.clone(), shown(&table, 60)];
        assert_eq!(steps[steps.len() - 3..], expected);
        // Nor does one that has no bar at all yet.
        let piped = "| Name | What |\n| --- | --- |\n| one | two |\n";
        assert_eq!(so_far(&format!("{piped}three ")), shown(piped, 60));
        // After an empty line it is a paragraph.
        let after = format!("{piped}\nthree ");
        assert_eq!(so_far(&after), shown(&after, 60));
    }

    #[test]
    fn escape_sequences_never_reach_the_terminal() {
        let text = "a\u{1b}[31mb\u{7} [c\u{1b}]8;;x\u{7}](https://a.dev)\n\n```\n\u{1b}[2J\td\n```";
        insta::assert_snapshot!(shown(text, 40), @r"
        ab {blue underlined}c<https://a.dev>

        {dim}│ {}    d
        ");
    }

    #[test]
    fn standalone_local_images_use_the_lookup_and_urls_and_links_stay_links() {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use stead_protocol::thread_log::ImageDimensions;

        use super::{LocalImageRef, local_images, render_with_images};
        use crate::app::{FileTarget, Hit};
        use crate::opener::LocalImage;

        let text = "Before ![chart](out/chart.png) after\n\n\
                    ![missing chart](out/missing.png)\n\n\
                    ![remote](https://example.com/pic.png)\n\n\
                    ![other](ftp://example.com/pic.png)\n\n\
                    ![inline](data:image/png;base64,AA==)\n\n\
                    ![proto](//cdn.example.com/pic.png)\n\n\
                    ![timestamp](2026-01-01T12:30:00.png)\n\n\
                    | col |\n| --- |\n| ![in table](out/table.png) |\n\n\
                    [![badge](out/badge.png)](https://example.com/ci)";
        assert_eq!(
            local_images(text),
            [
                LocalImageRef {
                    alt: "chart".to_owned(),
                    dest: "out/chart.png".to_owned(),
                },
                LocalImageRef {
                    alt: "missing chart".to_owned(),
                    dest: "out/missing.png".to_owned(),
                },
                LocalImageRef {
                    alt: "timestamp".to_owned(),
                    dest: "2026-01-01T12:30:00.png".to_owned(),
                },
            ]
        );

        let looked_up = RefCell::new(Vec::new());
        let lookup = |dest: &str| {
            looked_up.borrow_mut().push(dest.to_owned());
            if dest == "out/chart.png" {
                LocalImage::Found {
                    path: PathBuf::from("/work/out/chart.png"),
                    media_type: "image/png".to_owned(),
                    dimensions: Some(ImageDimensions {
                        width: 320,
                        height: 200,
                    }),
                    size: 2048,
                }
            } else {
                LocalImage::Missing
            }
        };
        let rows = render_with_images(text, false, Colors::On, 60, Some(&lookup));
        assert_eq!(
            looked_up.into_inner(),
            vec![
                "out/chart.png".to_owned(),
                "out/missing.png".to_owned(),
                "2026-01-01T12:30:00.png".to_owned(),
            ]
        );
        assert_eq!(
            dump(&rows),
            "Before\n\
             {blue underlined}chart · PNG · 320×200 · 2 KB\n\
             after\n\n\
             {dim}missing chart · missing (out/missing.png)\n\n\
             {blue underlined}remote<https://example.com/pic.png>\n\n\
             other{dim} (ftp://example.com/pic.png)\n\n\
             inline{dim} (data:image/png;base64,AA==)\n\n\
             proto{dim} (//cdn.example.com/pic.png)\n\n\
             {dim}timestamp · missing (2026-01-01T12:30:00.png)\n\n\
             {bold}col{}\n\
             {dim}────────────────────────\n\
             in table{dim} (out/table.png){}\n\n\
             {blue underlined}badge<https://example.com/ci>"
        );
        assert_eq!(
            local_images("![a ![b](inner.png) c](outer.png)"),
            [LocalImageRef {
                alt: "a b c".to_owned(),
                dest: "outer.png".to_owned(),
            }]
        );
        assert_eq!(
            rows[1].hit(0),
            Some(&Hit::OpenFile(FileTarget::Path(PathBuf::from(
                "/work/out/chart.png"
            ))))
        );
        assert_eq!(rows[4].hit(0), None);
    }
}
