//! What moves while the agent works: spinners, and a shimmer over what it does.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::rows::Row;
use crate::config::Motion;

/// The spinner's frames, and how many milliseconds each one takes.
const SPINNER: ([&str; 10], u64) = (["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"], 90);
const SLOW_SPINNER: ([&str; 4], u64) = (["⠋", "⠹", "⠴", "⠇"], 500);

/// What is there instead where nothing spins.
const STILL: &str = "●";

/// How many columns the shimmer moves in a second.
const SPEED: f64 = 22.0;

/// How many columns it is out of sight before it comes again.
const PAUSE: f64 = 14.0;

/// How far left of the text it starts.
const START: f64 = 5.0;

/// How much moves, and what moment it is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pulse {
    pub(crate) motion: Motion,
    pub(crate) millis: u64,
}

impl Pulse {
    /// The same moment, with nothing that moves.
    pub(super) fn still(self) -> Self {
        Self {
            motion: Motion::Off,
            ..self
        }
    }

    /// Whether text shows at a steady pace, however it arrives.
    pub(crate) fn is_smooth(self) -> bool {
        self.motion != Motion::Off
    }

    /// What shows that something is running.
    pub(super) fn spinner(self) -> &'static str {
        fn frame<const N: usize>(
            (frames, each): ([&'static str; N], u64),
            at: u64,
        ) -> &'static str {
            frames[(at / each) as usize % N]
        }
        match self.motion {
            Motion::Full => frame(SPINNER, self.millis),
            Motion::Reduced => frame(SLOW_SPINNER, self.millis),
            Motion::Off => STILL,
        }
    }

    /// A row with a light band that moves over its text.
    ///
    /// It only has the terminal's own foreground and dark grey, so it suits light and dark themes.
    pub(super) fn shimmer(self, mut row: Row) -> Row {
        if self.motion != Motion::Full {
            return row;
        }
        // One character on the screen can be several in the text.
        let symbols: Vec<_> = row.line.styled_graphemes(Style::new()).collect();
        let at = self.millis as f64 / 1000.0 * SPEED;
        let band = at.rem_euclid(symbols.len() as f64 + PAUSE) - START;
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (column, symbol) in symbols.iter().enumerate() {
            let style = match (column as f64 - band).abs() {
                ..1.5 => Style::new().bold(),
                ..4.0 => Style::new(),
                _ => Style::new().fg(Color::DarkGray),
            };
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(symbol.symbol),
                _ => spans.push(Span::styled(symbol.symbol.to_owned(), style)),
            }
        }
        row.line.spans = spans;
        row
    }

    /// The same for a text on its own.
    pub(super) fn shimmer_text(self, text: &str) -> Row {
        self.shimmer(Line::from(text.to_owned()).into())
    }
}

/// A moment without motion, for tests.
#[cfg(test)]
pub(super) const STILL_PULSE: Pulse = Pulse {
    motion: Motion::Off,
    millis: 0,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn at(motion: Motion, millis: u64) -> Pulse {
        Pulse { motion, millis }
    }

    #[test]
    fn the_spinner_is_slower_with_less_motion() {
        let frames = |motion| {
            let mut frames: Vec<_> = (0..1000).map(|it| at(motion, it).spinner()).collect();
            frames.dedup();
            frames.len()
        };
        assert_eq!(frames(Motion::Full), 12);
        assert_eq!(frames(Motion::Reduced), 2);
        assert_eq!(frames(Motion::Off), 1);
    }

    #[test]
    fn the_shimmer_leaves_the_text_as_it_is() {
        for millis in (0..2000).step_by(66) {
            // The accent is a character of its own.
            let text = "cargo te\u{301}st 日本 👩‍💻";
            let row = at(Motion::Full, millis).shimmer_text(text);
            assert_eq!(row.line.to_string(), text);
            let split = |it: &Span<'_>| it.content.starts_with(['\u{301}', '\u{200d}', '💻']);
            assert!(!row.line.iter().any(split), "{millis}");
            for span in row.line.spans {
                assert!(matches!(span.style.fg, None | Some(Color::DarkGray)));
                assert_eq!((span.style.bg, span.style.underline_color), (None, None));
            }
        }
        for motion in [Motion::Reduced, Motion::Off] {
            let row = at(motion, 400).shimmer_text("Working");
            assert_eq!(row.line, Span::raw("Working").into());
        }
    }
}
