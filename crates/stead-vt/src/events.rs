//! What a program tells the terminal, and what it asks it.

use libghostty_vt::Terminal;
use libghostty_vt::effect::{
    ClipboardWrite, ClipboardWriteError, ConformanceLevel, DeviceAttributeFeature,
    DeviceAttributes, DeviceType, OnBell, OnClipboardWrite, OnColorScheme, OnDeviceAttributes,
    OnPtyWrite, OnPwdChanged, OnReset, OnSemanticPrompt, OnSize, OnTitleChanged,
    PrimaryDeviceAttributes, Replied, SecondaryDeviceAttributes, SemanticPrompt,
    TertiaryDeviceAttributes,
};
use libghostty_vt::report::{ColorScheme, SizeReportSize};

use crate::{ClipboardTarget, ColourScheme, Emulator, Error};

/// Something a program told the terminal that isn't part of the screen.
///
/// `OSC 133` marks and `OSC 8` hyperlinks belong to the text they were sent with, so they are on
/// each [`Line`](crate::Line) and [`Cell`](crate::Cell) instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The program set the title (`OSC 0` or `OSC 2`), or cleared it when this is empty.
    Title(String),
    /// The program said which directory it is in, or took that back when this is empty.
    ///
    /// This is what it sent. For `OSC 7` that is a `file://` URL, with the name of the host and
    /// with some characters percent-encoded. The other sequences for this (`OSC 9;9` and
    /// `OSC 1337;CurrentDir`) send a plain path.
    WorkingDirectory(String),
    /// The program rang the bell.
    Bell,
    /// The program wrote to the clipboard, with `OSC 52` or one of the newer sequences for it
    /// (`OSC 5522` and `OSC 1337;Copy`). An `OSC 52` that names several clipboards at once, such as
    /// `pc`, isn't recognised.
    ClipboardWrite {
        /// Which clipboard it wrote to.
        target: ClipboardTarget,
        /// The text, already decoded. Empty to clear the clipboard.
        text: Vec<u8>,
    },
}

impl Emulator {
    /// Takes the events since the last call, oldest first.
    ///
    /// They are kept until they are taken, so take them after each [`Self::feed`]. A snapshot fed to
    /// a fresh emulator raises the events for the title and the working directory it holds.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.effects().events)
    }

    /// Sets whether the emulator answers the queries in the output, such as for the cursor's
    /// position. It doesn't until this turns it on.
    ///
    /// Exactly one emulator may answer for a program: the PTY holder's, not a client's. Queries for
    /// the size of the window (`CSI 14 t` and the like), for the clipboard (`OSC 52`) and for images
    /// get no answer, because Stead has none to give. A clipboard read with kitty's protocol
    /// (`OSC 5522`) is refused, as that protocol allows.
    pub fn set_query_replies(&mut self, on: bool) {
        self.effects().replying = on;
    }

    /// Takes the answers since the last call, to be written to the PTY as input for the program.
    ///
    /// They are kept until they are taken, so take them after each [`Self::feed`]. Take them after
    /// [`Self::resize`] too, because a program can ask to be told about that (mode 2048), and after
    /// [`Self::set_palette`], because it can ask to be told when the scheme changes (mode 2031).
    /// It is also told the size as soon as it asks. Both size reports give the size in pixels as 0,
    /// because Stead doesn't know it.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.effects().replies)
    }

    pub(crate) fn effects(&mut self) -> &mut Effects {
        self.terminal
            .effect_handler_mut()
            .expect("Emulator::new registered it")
    }
}

/// Collects what libghostty-vt reports while it reads the output.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    events: Vec<Event>,
    replying: bool,
    replies: Vec<u8>,
    scheme: ColourScheme,
    /// Whether the program ever sent an `OSC 133` mark. A snapshot of one that didn't has none to
    /// write.
    pub(crate) sent_prompt_marks: bool,
}

impl Effects {
    /// Has `terminal` report to a new `Effects`.
    pub(crate) fn register(terminal: &mut Terminal<'_>) -> Result<(), Error> {
        terminal
            .register_effects(Self::default())?
            .with_on_title_changed()?
            .with_on_pwd_changed()?
            .with_on_reset()?
            .with_on_bell()?
            .with_on_clipboard_write()?
            .with_on_pty_write()?
            .with_on_device_attributes()?
            .with_on_color_scheme()?
            .with_on_size()?
            .with_on_semantic_prompt()?;
        Ok(())
    }

    /// Answers `CSI ? 996 n` with `scheme` from now on, and tells a program that `asked` (mode
    /// 2031) when that is a change.
    pub(crate) fn set_scheme(&mut self, scheme: ColourScheme, asked: bool) {
        let changed = self.scheme != scheme;
        self.scheme = scheme;
        if changed && asked && self.replying {
            let mut report = [0; 16];
            // The report is 9 bytes long.
            if let Ok(len) = ghostty_scheme(scheme).encode(&mut report) {
                self.replies.extend_from_slice(&report[..len]);
            }
        }
    }
}

impl OnTitleChanged for Effects {
    fn on_title_changed(&mut self, terminal: &Terminal<'_>) {
        let title = lossy(terminal.title());
        self.events.push(Event::Title(title));
    }
}

impl OnPwdChanged for Effects {
    fn on_pwd_changed(&mut self, terminal: &Terminal<'_>) {
        let directory = lossy(terminal.pwd());
        self.events.push(Event::WorkingDirectory(directory));
    }
}

/// The text the program sent. Reading it back from the terminal has no reason to fail.
fn lossy(text: libghostty_vt::error::Result<&[u8]>) -> String {
    String::from_utf8_lossy(text.unwrap_or_default()).into_owned()
}

impl OnReset for Effects {
    fn on_reset(&mut self, _terminal: &Terminal<'_>) {
        // A reset clears these two without reporting that they changed.
        self.events.push(Event::Title(String::new()));
        self.events.push(Event::WorkingDirectory(String::new()));
    }
}

impl OnSemanticPrompt for Effects {
    fn on_semantic_prompt<'t>(&mut self, _terminal: &'t Terminal<'_>, _event: SemanticPrompt<'t>) {
        self.sent_prompt_marks = true;
    }
}

impl OnBell for Effects {
    fn on_bell(&mut self, _terminal: &Terminal<'_>) {
        self.events.push(Event::Bell);
    }
}

impl OnClipboardWrite for Effects {
    fn on_clipboard_write<'t>(
        &mut self,
        _terminal: &'t Terminal<'_>,
        write: ClipboardWrite<'t>,
    ) -> Replied {
        // Kitty's clipboard protocol (OSC 5522) ends up here too, and can offer several formats.
        let mut contents = write.contents();
        let is_clear = contents.len() == 0;
        let text = contents.find(|content| content.mime.starts_with(b"text/plain"));
        if text.is_none() && !is_clear {
            return write.reply(Err(ClipboardWriteError::Unsupported)).finish();
        }
        self.events.push(Event::ClipboardWrite {
            target: write.location(),
            text: text.map(|text| text.data.to_vec()).unwrap_or_default(),
        });
        write.reply(Ok(())).finish()
    }
}

impl OnPtyWrite for Effects {
    fn on_pty_write<'t>(&mut self, _terminal: &'t Terminal<'_>, reply: &'t [u8]) {
        if self.replying && !answers_size_query(reply) {
            self.replies.extend_from_slice(reply);
        }
    }
}

/// Whether `reply` is libghostty-vt's answer to `CSI 14 t`, `16 t`, `18 t` or `19 t`, which it
/// gives because [`OnSize`] is there for mode 2048. The reports of that mode start with `CSI 48`.
fn answers_size_query(reply: &[u8]) -> bool {
    let starts: [&[u8]; 4] = [b"\x1b[4;", b"\x1b[6;", b"\x1b[8;", b"\x1b[9;"];
    reply.ends_with(b"t") && starts.iter().any(|start| reply.starts_with(start))
}

impl OnDeviceAttributes for Effects {
    fn on_device_attributes(&mut self, _terminal: &Terminal<'_>) -> Option<DeviceAttributes> {
        // libghostty-vt's own answer, a VT220 with colours, plus clipboard writes. Programs such as
        // nvim look for those before they use OSC 52.
        const PRIMARY: PrimaryDeviceAttributes = PrimaryDeviceAttributes::new(
            ConformanceLevel::VT220,
            &[
                DeviceAttributeFeature::ANSI_COLOR,
                DeviceAttributeFeature::CLIPBOARD,
            ],
        );
        Some(DeviceAttributes {
            primary: PRIMARY,
            secondary: SecondaryDeviceAttributes {
                device_type: DeviceType::VT220,
                firmware_version: 0,
                rom_cartridge: 0,
            },
            tertiary: TertiaryDeviceAttributes::default(),
        })
    }
}

impl OnSize for Effects {
    fn on_size(&mut self, terminal: &Terminal<'_>) -> Option<SizeReportSize> {
        Some(SizeReportSize {
            rows: terminal.rows().ok()?,
            columns: terminal.cols().ok()?,
            // Stead doesn't know the size of a cell in pixels.
            cell_width: 0,
            cell_height: 0,
        })
    }
}

impl OnColorScheme for Effects {
    fn on_color_scheme(&mut self, _terminal: &Terminal<'_>) -> Option<ColorScheme> {
        Some(ghostty_scheme(self.scheme))
    }
}

fn ghostty_scheme(scheme: ColourScheme) -> ColorScheme {
    match scheme {
        ColourScheme::Dark => ColorScheme::Dark,
        ColourScheme::Light => ColorScheme::Light,
    }
}
