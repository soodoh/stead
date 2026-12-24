//! The composer: a plain text editor with a cursor. Text and motions go in; the text, and
//! its rows with the cursor's place in them, come out.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::{TAB, printable};

/// The Draft being written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composer {
    text: String,
    /// The byte the cursor is before.
    cursor: usize,
}

/// The composer's text as it shows at some width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerRows {
    /// The text's rows. There is always one.
    pub rows: Vec<String>,
    /// The row the cursor is in.
    pub cursor_row: usize,
    /// The column the cursor is in, which is one past the row's width after a full row.
    pub cursor_column: usize,
}

impl Composer {
    /// The text so far.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Inserts `text` at the cursor, without terminal escape sequences and control
    /// characters. Newlines of any kind become `\n`.
    pub fn insert(&mut self, text: &str) {
        let text = printable(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
    }

    /// Puts `text` before what is there, on lines of its own. The cursor stays where it is
    /// in the text.
    pub fn restore(&mut self, text: &str) {
        let mut before = text.to_owned();
        if !self.text.is_empty() {
            before.push('\n');
        }
        self.text.insert_str(0, &before);
        self.cursor += before.len();
    }

    /// Deletes the character before the cursor.
    pub fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.replace_range(self.cursor..end, "");
    }

    /// Deletes the character after the cursor.
    pub fn delete(&mut self) {
        let start = self.cursor;
        self.right();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Moves the cursor one character back.
    pub fn left(&mut self) {
        let before = self.text[..self.cursor].graphemes(true).next_back();
        self.cursor -= before.map_or(0, str::len);
    }

    /// Moves the cursor one character on.
    pub fn right(&mut self) {
        let after = self.text[self.cursor..].graphemes(true).next();
        self.cursor += after.map_or(0, str::len);
    }

    /// Moves the cursor to the start of its line.
    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
    }

    /// Moves the cursor to the end of its line.
    pub fn end(&mut self) {
        let rest = &self.text[self.cursor..];
        self.cursor += rest.find('\n').unwrap_or(rest.len());
    }

    /// Empties the composer, and returns the text it had.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    /// The text in rows at most `width` columns wide, which break anywhere.
    pub fn rows(&self, width: usize) -> ComposerRows {
        let mut rows = vec![String::new()];
        let mut column = 0;
        let mut cursor = (0, 0);
        for (at, grapheme) in self.text.grapheme_indices(true) {
            let shown = if grapheme == "\t" { TAB } else { grapheme };
            if grapheme != "\n" && column > 0 && column + shown.width() > width {
                rows.push(String::new());
                column = 0;
            }
            if at <= self.cursor {
                cursor = (rows.len() - 1, column);
            }
            if grapheme == "\n" {
                rows.push(String::new());
                column = 0;
            } else {
                rows.last_mut().expect("there is a row").push_str(shown);
                column += shown.width();
            }
        }
        if self.cursor == self.text.len() {
            cursor = (rows.len() - 1, column);
        }
        ComposerRows {
            rows,
            cursor_row: cursor.0,
            cursor_column: cursor.1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Composer;

    fn composer(text: &str) -> Composer {
        let mut composer = Composer::default();
        composer.insert(text);
        composer
    }

    /// The rows at `width`, with the cursor as `|`.
    fn shown(composer: &Composer, width: usize) -> Vec<String> {
        let mut layout = composer.rows(width);
        let row = &mut layout.rows[layout.cursor_row];
        let at = row
            .char_indices()
            .map(|(at, _)| at)
            .chain([row.len()])
            .find(|at| unicode_width::UnicodeWidthStr::width(&row[..*at]) == layout.cursor_column)
            .expect("the cursor is between characters");
        row.insert(at, '|');
        layout.rows
    }

    #[test]
    fn edits_happen_at_the_cursor() {
        let mut composer = composer("one\ntwo");
        composer.home();
        composer.insert("> ");
        composer.end();
        composer.insert("!");
        assert_eq!(composer.text(), "one\n> two!");
        composer.left();
        composer.backspace();
        assert_eq!(composer.text(), "one\n> tw!");
        composer.right();
        composer.right();
        composer.backspace();
        assert_eq!(composer.text(), "one\n> tw");
        assert_eq!(composer.take(), "one\n> tw");
        composer.backspace();
        composer.left();
        assert_eq!(composer.text(), "");
    }

    #[test]
    fn delete_takes_the_character_after_the_cursor() {
        let mut composer = composer("ae\u{301}b");
        composer.delete();
        assert_eq!(composer.text(), "ae\u{301}b");
        composer.home();
        composer.right();
        composer.delete();
        assert_eq!(composer.text(), "ab");
        composer.insert("-");
        assert_eq!(composer.text(), "a-b");
    }

    #[test]
    fn a_character_of_several_code_points_is_deleted_whole() {
        let mut composer = composer("a👩‍👩‍👧e\u{301}");
        composer.backspace();
        assert_eq!(composer.text(), "a👩‍👩‍👧");
        composer.backspace();
        assert_eq!(composer.text(), "a");
    }

    #[test]
    fn pasted_text_keeps_its_lines_and_tabs_but_no_escape_sequences() {
        let composer = composer("a\r\nb\rc\td\u{1b}[31m");
        assert_eq!(composer.text(), "a\nb\nc\td");
        assert_eq!(shown(&composer, 10), ["a", "b", "c    d|"]);
    }

    #[test]
    fn rows_break_anywhere_and_know_where_the_cursor_is() {
        let mut composer = composer("abcdef\n日本");
        assert_eq!(shown(&composer, 4), ["abcd", "ef", "日本|"]);
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "ef", "日|本"]);
        composer.home();
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "ef|", "日本"]);
        composer.left();
        composer.left();
        assert_eq!(shown(&composer, 4), ["abcd", "|ef", "日本"]);
        assert_eq!(shown(&Composer::default(), 4), ["|"]);
    }

    #[test]
    fn restored_text_goes_before_what_was_written_since() {
        let mut composer = composer("new");
        composer.restore("old");
        composer.insert("er");
        assert_eq!(composer.text(), "old\nnewer");
        composer.take();
        composer.restore("old");
        assert_eq!(composer.text(), "old");
    }
}
