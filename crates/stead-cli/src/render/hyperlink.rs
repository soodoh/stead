//! Web addresses as OSC 8 hyperlinks, which most terminals let the user click.
//!
//! ratatui has no links, so they are written into the cells that show them once those are drawn.
//! Each cell carries the whole sequence, since ratatui only redraws the ones that change. They
//! share an `id`, by which the terminal knows them for one link, even over several lines.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU16;
use std::ops::Range;

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::text::{is_url, urls};

/// The columns of a line that link to a web address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Link {
    columns: Range<usize>,
    url: String,
}

impl Link {
    /// A link from `columns` to `url`, if that is a web address.
    pub(super) fn new(columns: Range<usize>, url: &str) -> Option<Self> {
        is_url(url).then(|| Self {
            columns,
            url: url.to_owned(),
        })
    }

    /// The columns it takes up.
    #[cfg(test)]
    pub(super) fn columns(&self) -> &Range<usize> {
        &self.columns
    }

    /// Where it leads.
    #[cfg(test)]
    pub(super) fn url(&self) -> &str {
        &self.url
    }

    /// The link `by` columns further to the right.
    pub(super) fn shifted(self, by: usize) -> Self {
        Self {
            columns: self.columns.start + by..self.columns.end + by,
            ..self
        }
    }

    /// The part of the link in the first `width` columns.
    pub(super) fn within(self, width: usize) -> Self {
        Self {
            columns: self.columns.start.min(width)..self.columns.end.min(width),
            ..self
        }
    }
}

/// The links in `text`, as a line of its own.
pub(super) fn in_line(text: &str) -> Vec<Link> {
    in_lines(&[text.to_owned()], text).remove(0)
}

/// The links in each of `lines`, which `text` was wrapped into. An address that is wider than a
/// line links from every line it is on.
pub(super) fn in_lines(lines: &[String], text: &str) -> Vec<Vec<Link>> {
    let mut links = vec![Vec::new(); lines.len()];
    // Wrapping leaves out no more than spaces, and an address has none.
    let joined = lines.concat();
    let mut from = 0;
    for url in urls(text).into_iter().map(|at| &text[at]) {
        let Some(start) = joined[from..].find(url).map(|at| from + at) else {
            continue;
        };
        let end = start + url.len();
        from = end;
        let mut line_start = 0;
        for (line, links) in lines.iter().zip(&mut links) {
            let on_line = |at: usize| at.clamp(line_start, line_start + line.len()) - line_start;
            let (first, last) = (on_line(start), on_line(end));
            if first < last {
                links.push(Link {
                    columns: line[..first].width()..line[..last].width(),
                    url: url.to_owned(),
                });
            }
            line_start += line.len();
        }
    }
    links
}

/// Draws `lines` in `area`, each with its links.
pub(super) fn draw_lines(
    frame: &mut Frame<'_>,
    lines: impl IntoIterator<Item = (Line<'static>, Vec<Link>)>,
    area: Rect,
) {
    let (lines, links): (Vec<_>, Vec<_>) = lines.into_iter().unzip();
    frame.render_widget(Paragraph::new(lines), area);
    for (row, links) in area.rows().zip(links) {
        write(frame.buffer_mut(), row, &links);
    }
}

/// Makes `links` of what `line` shows. Where two are in the same place, the first one counts.
pub(super) fn write(buffer: &mut Buffer, line: Rect, links: &[Link]) {
    let line = line.intersection(buffer.area);
    if line.is_empty() {
        return;
    }
    for Link { columns, url } in links {
        let column = |at: usize| {
            let at = u16::try_from(at).unwrap_or(u16::MAX);
            line.x.saturating_add(at).min(line.right())
        };
        let (mut x, end) = (column(columns.start), column(columns.end));
        while x < end {
            let cell = &mut buffer[(x, line.y)];
            let width = NonZeroU16::new(cell.cell_width()).unwrap_or(NonZeroU16::MIN);
            let shown = cell.symbol();
            if !shown.starts_with('\x1b') {
                let linked = linked(shown, url);
                cell.set_symbol(&linked)
                    .set_diff_option(CellDiffOption::ForcedWidth(width));
            }
            x = x.saturating_add(width.get());
        }
    }
}

/// `shown` as a link to `url`. The links to one address are one link to the terminal.
pub(super) fn linked(shown: &str, url: &str) -> String {
    let mut id = DefaultHasher::new();
    url.hash(&mut id);
    let id = id.finish();
    let url = encoded(url);
    format!("\x1b]8;id={id:x};{url}\x1b\\{shown}\x1b]8;;\x1b\\")
}

/// `url` with only what an OSC 8 sequence may have.
fn encoded(url: &str) -> String {
    let encoded = url.bytes().map(|byte| match byte {
        b'!'..=b'~' => char::from(byte).to_string(),
        byte => format!("%{byte:02X}"),
    });
    encoded.collect()
}
