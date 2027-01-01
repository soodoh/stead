//! The parts of `config.toml` that say how things look.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::value::{MapAccessDeserializer, StrDeserializer};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::settings::choices;

/// A color: one of the terminal's own by name, one of its 256 by index, or `#rrggbb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub ratatui::style::Color);

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string().to_lowercase())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.parse().map(Self).map_err(|_| {
            D::Error::custom(format_args!(
                "`{name}` is not a color; write a name such as \"blue\", an index such as \"208\", or \
                 \"#rrggbb\""
            ))
        })
    }
}

impl JsonSchema for Color {
    fn schema_name() -> Cow<'static, str> {
        "Color".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A color: a name such as \"blue\" or \"lightred\", an index from \"0\" to \
                \"255\", or \"#rrggbb\". A name is one of the terminal's own colors.",
        })
    }
}

/// `[harness.<name>]`: how a Harness looks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct HarnessLook {
    /// Its icon: any glyph or text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Its icon's color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// A name to show beside the icon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The Harnesses that have a look of their own.
pub(super) fn default_harnesses() -> BTreeMap<String, HarnessLook> {
    [
        // nf-cod-claude
        ("claude", "\u{ec82}", (0xd9, 0x77, 0x57)),
        ("pi", "π", (0x7a, 0xa2, 0xf7)),
        // nf-fa-google
        ("agy", "\u{f1a0}", (0x42, 0x85, 0xf4)),
    ]
    .into_iter()
    .map(|(name, icon, (red, green, blue))| {
        let look = HarnessLook {
            icon: Some(icon.to_owned()),
            color: Some(Color(ratatui::style::Color::Rgb(red, green, blue))),
            label: None,
        };
        (name.to_owned(), look)
    })
    .collect()
}

/// Reads `[harness]` over the looks that Harnesses have already.
pub(super) fn harnesses<'de, D: Deserializer<'de>>(
    file: D,
) -> Result<BTreeMap<String, HarnessLook>, D::Error> {
    let mut looks = default_harnesses();
    for (name, file) in BTreeMap::<String, HarnessLook>::deserialize(file)? {
        let look = looks.entry(name).or_default();
        look.icon = file.icon.or(look.icon.take());
        look.color = file.color.or(look.color);
        look.label = file.label.or(look.label.take());
    }
    Ok(looks)
}

/// `[statusline]`: the lines under the composer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Statusline {
    /// How the segments are drawn.
    pub style: StatuslineStyle,
    /// What goes between two segments, instead of the style's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub separator: Option<String>,
    /// The lines, each a list of segments. With none, nothing shows under the composer.
    pub lines: Vec<Vec<Segment>>,
}

impl Default for Statusline {
    fn default() -> Self {
        use SegmentName::{Context, Effort, Env, Mode, Model, Options, Usage, Workspace};
        Self {
            style: StatuslineStyle::default(),
            separator: None,
            lines: vec![
                [Model, Effort, Options, Mode, Usage, Context]
                    .map(Segment::from)
                    .into(),
                [Env, Workspace].map(Segment::from).into(),
            ],
        }
    }
}

choices! {
    /// How the statusline's segments are drawn.
    StatuslineStyle {
        /// Each on a background of its own.
        Chips,
        /// Text with a powerline glyph between.
        Powerline,
        /// Text with a dot between.
        Plain,
    }

    /// Where the mode shows.
    IndicatorPosition {
        /// In the composer's border.
        ComposerBorder,
        /// Before the composer's text.
        ComposerPrefix,
        /// In the statusline.
        Statusline,
        /// Nowhere.
        Hidden,
    }
}

/// What a segment of the statusline shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SegmentName {
    /// The model.
    Model,
    /// The reasoning effort.
    Effort,
    /// Model options that are on or non-default.
    Options,
    /// The Thread's mode, when it isn't supervised.
    Mode,
    /// What is left of the account's quota, or used of it.
    Usage,
    /// How full the context window is.
    Context,
    /// The branch and its changes.
    Git,
    /// The Environment.
    Env,
    /// The checkout or Worktree.
    Workspace,
    /// The composer's mode.
    Vim,
}

/// A segment of the statusline. In the file it is a name, or a table when it has a format or a
/// color: `{ segment = "git", color = "green" }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(into = "SegmentForm")]
pub struct Segment {
    /// What it shows.
    pub segment: SegmentName,
    /// Its text, with placeholders such as `{branch}`, instead of its own.
    pub format: Option<String>,
    /// Its color, instead of its own.
    pub color: Option<Color>,
}

impl From<SegmentName> for Segment {
    fn from(segment: SegmentName) -> Self {
        Self {
            segment,
            format: None,
            color: None,
        }
    }
}

/// How the file writes a [`Segment`].
#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum SegmentForm {
    /// A segment as it comes.
    Name(SegmentName),
    /// A segment with a format or a color of its own.
    Table(SegmentTable),
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct SegmentTable {
    /// What it shows.
    segment: SegmentName,
    /// Its text, with placeholders such as `{branch}`, instead of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    /// Its color, instead of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<Color>,
}

impl From<Segment> for SegmentForm {
    fn from(segment: Segment) -> Self {
        match segment {
            Segment {
                segment,
                format: None,
                color: None,
            } => Self::Name(segment),
            Segment {
                segment,
                format,
                color,
            } => Self::Table(SegmentTable {
                segment,
                format,
                color,
            }),
        }
    }
}

impl JsonSchema for Segment {
    fn schema_name() -> Cow<'static, str> {
        "Segment".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        SegmentForm::json_schema(generator)
    }
}

// Not `#[serde(untagged)]`, which says of every mistake only that nothing matched.
impl<'de> Deserialize<'de> for Segment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Form;

        impl<'de> Visitor<'de> for Form {
            type Value = Segment;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a segment's name, or a table with its `segment`")
            }

            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<Segment, E> {
                SegmentName::deserialize(StrDeserializer::new(name)).map(Segment::from)
            }

            fn visit_map<A: MapAccess<'de>>(self, table: A) -> Result<Segment, A::Error> {
                let table = SegmentTable::deserialize(MapAccessDeserializer::new(table))?;
                Ok(Segment {
                    segment: table.segment,
                    format: table.format,
                    color: table.color,
                })
            }
        }

        deserializer.deserialize_any(Form)
    }
}

/// Reads fields of a table each over its own default, so that the file can give one part of a
/// field and leave the rest as it comes.
macro_rules! over_defaults {
    ($table:ident: $field:ident as $file:ident for $($name:ident)+) => {
        impl $table {
            $(fn $name<'de, D: Deserializer<'de>>(file: D) -> Result<$field, D::Error> {
                Ok($file::deserialize(file)?.over(Self::default().$name))
            })+
        }
    };
}

/// `[mode_indicator]`: shows the composer's mode, and the Thread's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ModeIndicator {
    /// Where it shows.
    pub position: IndicatorPosition,
    /// The composer in INSERT.
    #[serde(deserialize_with = "ModeIndicator::insert")]
    #[schemars(with = "ModeLookInFile")]
    pub insert: ModeLook,
    /// The composer in NORMAL.
    #[serde(deserialize_with = "ModeIndicator::normal")]
    #[schemars(with = "ModeLookInFile")]
    pub normal: ModeLook,
    /// A Thread that asks before it edits files or runs commands.
    #[serde(deserialize_with = "ModeIndicator::supervised")]
    #[schemars(with = "ModeLookInFile")]
    pub supervised: ModeLook,
    /// A Thread that edits files without asking.
    #[serde(deserialize_with = "ModeIndicator::accept_edits")]
    #[schemars(with = "ModeLookInFile")]
    pub accept_edits: ModeLook,
    /// A Thread whose Harness decides what to ask.
    #[serde(deserialize_with = "ModeIndicator::auto")]
    #[schemars(with = "ModeLookInFile")]
    pub auto: ModeLook,
    /// A Thread that never asks.
    #[serde(deserialize_with = "ModeIndicator::full_access")]
    #[schemars(with = "ModeLookInFile")]
    pub full_access: ModeLook,
    /// A Thread that plans.
    #[serde(deserialize_with = "ModeIndicator::plan")]
    #[schemars(with = "ModeLookInFile")]
    pub plan: ModeLook,
}

/// How a mode shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModeLook {
    /// The text. An empty one shows nothing.
    pub text: String,
    /// The text's color.
    pub color: Color,
}

/// How a mode shows.
#[derive(Deserialize, JsonSchema)]
struct ModeLookInFile {
    /// The text. An empty one shows nothing.
    text: Option<String>,
    /// The text's color.
    color: Option<Color>,
}

impl ModeLookInFile {
    fn over(self, default: ModeLook) -> ModeLook {
        ModeLook {
            text: self.text.unwrap_or(default.text),
            color: self.color.unwrap_or(default.color),
        }
    }
}

over_defaults!(ModeIndicator: ModeLook as ModeLookInFile
    for insert normal supervised accept_edits auto full_access plan);

impl Default for ModeIndicator {
    fn default() -> Self {
        use ratatui::style::Color::{Blue, Gray, Green, LightCyan, LightRed, Yellow};
        let look = |text: &str, color| ModeLook {
            text: text.to_owned(),
            color: Color(color),
        };
        Self {
            position: IndicatorPosition::default(),
            insert: look("INSERT", Green),
            normal: look("NORMAL", Blue),
            supervised: look("", Gray),
            accept_edits: look("⏵⏵ accept edits", Yellow),
            auto: look("⏵⏵ auto", Yellow),
            full_access: look("⚠ full access", LightRed),
            plan: look("⏸ plan", LightCyan),
        }
    }
}

/// `[chips]`: how the commands, skills, files and images in a message look.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Chips {
    /// Show them as the text they stand for.
    pub plain: bool,
    /// Commands, such as `/clear`.
    #[serde(deserialize_with = "Chips::commands")]
    #[schemars(with = "ChipInFile")]
    pub commands: Chip,
    /// Skills, such as `$review`.
    #[serde(deserialize_with = "Chips::skills")]
    #[schemars(with = "ChipInFile")]
    pub skills: Chip,
    /// Files, such as `@src/main.rs`.
    #[serde(deserialize_with = "Chips::files")]
    #[schemars(with = "ChipInFile")]
    pub files: Chip,
    /// Images.
    #[serde(deserialize_with = "Chips::images")]
    #[schemars(with = "ChipInFile")]
    pub images: Chip,
}

/// How one kind of chip looks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Chip {
    /// Its icon: any glyph or text. An empty one shows nothing.
    pub icon: String,
    /// Its color.
    pub color: Color,
}

/// How one kind of chip looks.
#[derive(Deserialize, JsonSchema)]
struct ChipInFile {
    /// Its icon: any glyph or text. An empty one shows nothing.
    icon: Option<String>,
    /// Its color.
    color: Option<Color>,
}

impl ChipInFile {
    fn over(self, default: Chip) -> Chip {
        Chip {
            icon: self.icon.unwrap_or(default.icon),
            color: self.color.unwrap_or(default.color),
        }
    }
}

over_defaults!(Chips: Chip as ChipInFile for commands skills files images);

impl Default for Chips {
    fn default() -> Self {
        use ratatui::style::Color::{Blue, Cyan, Green, Magenta};
        let chip = |icon: char, color| Chip {
            icon: icon.to_string(),
            color: Color(color),
        };
        Self {
            plain: false,
            // nf-fa-terminal, nf-fa-lightbulb_o, nf-fa-file and nf-fa-image
            commands: chip('\u{f120}', Blue),
            skills: chip('\u{f0eb}', Magenta),
            files: chip('\u{f15b}', Cyan),
            images: chip('\u{f03e}', Green),
        }
    }
}
