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
        let count: usize = row
            .line
            .spans
            .iter()
            .map(|it| it.content.chars().count())
            .sum();
        let at = self.millis as f64 / 1000.0 * SPEED;
        let band = at.rem_euclid(count as f64 + PAUSE) - START;
        let chars = row.line.spans.iter().flat_map(|it| it.content.chars());
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (column, c) in chars.enumerate() {
            let style = match (column as f64 - band).abs() {
                ..1.5 => Style::new().bold(),
                ..4.0 => Style::new(),
                _ => Style::new().fg(Color::DarkGray),
            };
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push(c),
                _ => spans.push(Span::styled(c.to_string(), style)),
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
            let row = at(Motion::Full, millis).shimmer_text("cargo tëst 日本");
            assert_eq!(row.line.to_string(), "cargo tëst 日本");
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
