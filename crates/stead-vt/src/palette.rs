//! The colours that queries are answered with.

use libghostty_vt::color;
use libghostty_vt::mode::Mode;

use crate::{Emulator, Error, Rgb};

/// The colours a Terminal is drawn with, unless its program sets others.
///
/// The default is Ghostty's dark one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Palette {
    /// The colour of text.
    pub foreground: Rgb,
    /// The colour behind text.
    pub background: Rgb,
    /// The colour of the cursor. `None` when it has that of the text.
    pub cursor: Option<Rgb>,
    /// The 256-colour table. The first 16 are the ANSI colours.
    pub colours: [Rgb; 256],
    /// Whether the colours are dark or light.
    pub scheme: ColourScheme,
}

/// Whether a [`Palette`] has light text on a dark background or the other way round.
#[expect(missing_docs, reason = "the names say it all")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColourScheme {
    #[default]
    Dark,
    Light,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            foreground: Rgb {
                r: 0xff,
                g: 0xff,
                b: 0xff,
            },
            background: Rgb {
                r: 0x28,
                g: 0x2c,
                b: 0x34,
            },
            cursor: None,
            colours: color::Palette::default().0,
            scheme: ColourScheme::Dark,
        }
    }
}

impl Emulator {
    /// Sets the colours that queries are answered with (`OSC 4`, `10`, `11` and `12`, and
    /// `CSI ? 996 n`). Until then they are those of [`Palette::default`].
    ///
    /// The colours a program set itself win over these until it resets them. Cells don't change,
    /// because they hold what the program asked for. A snapshot holds only the colours the program
    /// set to something else than these.
    ///
    /// When the scheme changes and the program asked to be told (mode 2031), it is, if this
    /// emulator [answers queries](Self::set_query_replies): take the replies after this too.
    pub fn set_palette(&mut self, palette: &Palette) -> Result<(), Error> {
        self.terminal
            .set_default_fg_color(Some(palette.foreground))?
            .set_default_bg_color(Some(palette.background))?
            .set_default_cursor_color(palette.cursor)?
            .set_default_color_palette(Some(color::Palette(palette.colours)))?;
        let asked = self.terminal.mode(Mode::COLOR_SCHEME_REPORT)?;
        self.effects().set_scheme(palette.scheme, asked);
        Ok(())
    }
}
