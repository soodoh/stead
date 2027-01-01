//! Steady's own settings, a [`Section`] for each feature. Their doc comments are also the
//! descriptions in the JSON Schema.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use stead_harness::AccessLevel;

use super::registry::Section;
pub use super::values::{SecretReference, SecretValue, Span};
use super::values::{interval, secrets};

/// Declares the values that a setting can have.
macro_rules! choices {
    ($($(#[$doc:meta])* $name:ident {
        $($(#[$value_doc:meta])* $value:ident,)+
    })+) => {$(
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$value_doc])* $value,)+
        }

        impl $name {
            /// Every one of them.
            pub const ALL: &[Self] = &[$(Self::$value,)+];
        }
    )+};
}

/// What this Environment is called.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct EnvironmentIdentity {
    /// The Environment's name.
    pub name: Option<String>,
    /// Its icon: any glyph or text.
    pub icon: Option<String>,
}

impl Section for EnvironmentIdentity {
    const TABLE: Option<&'static str> = Some("environment");
}

/// The network listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Listen {
    /// Where Steady listens for paired Devices: an address such as `"127.0.0.1:7333"`, or a
    /// table with that and more. Without an address, Steady doesn't listen on the network.
    #[serde(deserialize_with = "listener")]
    #[schemars(schema_with = "listener_schema")]
    pub listen: Listener,
}

impl Section for Listen {
    const TABLE: Option<&'static str> = None;
}

/// `listen = "<address>"`, or `[listen]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Listener {
    /// The IP address and port to listen on.
    #[schemars(schema_with = "address_schema")]
    pub address: Option<SocketAddr>,
    /// The URL that Devices reach Steady at, such as an HTTPS proxy's. Pairing links have it.
    pub public_url: Option<String>,
}

fn listener<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Listener, D::Error> {
    struct InFile;

    impl<'de> Visitor<'de> for InFile {
        type Value = Listener;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an address or a table")
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Listener, E> {
            let address = text.parse().map_err(|_| {
                E::custom(format_args!(
                    "`{text}` is not an IP address and a port, such as \"127.0.0.1:7333\""
                ))
            })?;
            Ok(Listener {
                address: Some(address),
                public_url: None,
            })
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Listener, A::Error> {
            Listener::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_any(InFile)
}

fn listener_schema(generator: &mut SchemaGenerator) -> Schema {
    let table = generator.subschema_for::<Listener>();
    json_schema!({ "anyOf": [address_schema(generator), table] })
}

fn address_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "string",
        "pattern": r"^([0-9.]+|\[[0-9A-Fa-f:.%]+\]):[0-9]+$",
    })
}

/// The web UI and other browser clients.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Web {
    /// Serve the web UI on the network listener.
    pub enabled: bool,
    /// An absolute directory to serve the web UI from, instead of the files that are built into
    /// Steady. It is for working on the web UI.
    pub dir: Option<String>,
    /// The origins whose pages may connect to Steady, besides Steady's own.
    pub allowed_origins: Vec<String>,
}

impl Section for Web {
    const TABLE: Option<&'static str> = Some("web");
}

/// Steady's log.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Log {
    /// The least severe events that are logged.
    pub level: LogLevel,
}

impl Section for Log {
    const TABLE: Option<&'static str> = Some("log");
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
        }
    }
}

choices! {
    /// How severe an event is.
    LogLevel {
        /// Something failed.
        Error,
        /// Something is wrong, and Steady goes on.
        Warn,
        /// What Steady does.
        Info,
        /// How it does it.
        Debug,
        /// Every detail.
        Trace,
    }
}

/// Keeping the machine awake.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct KeepAwake {
    /// Keep the machine awake while a Turn runs, or a Thread has Background work. On by default
    /// on macOS, and off elsewhere.
    pub keep_awake: Option<bool>,
}

impl Section for KeepAwake {
    const TABLE: Option<&'static str> = None;
}

/// Harness and Terminal child processes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Harness {
    /// Value to raise `oom_score_adj` to on Harness and Terminal child processes on Linux, from 0
    /// to 1000 (`0` disables). Steady and holders keep their own score.
    #[serde(deserialize_with = "oom_score_adj")]
    #[schemars(range(min = 0, max = 1000))]
    pub oom_score_adj: u16,
}

impl Section for Harness {
    const TABLE: Option<&'static str> = Some("harness");
}

impl Default for Harness {
    fn default() -> Self {
        Self { oom_score_adj: 500 }
    }
}

fn oom_score_adj<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    let score = i64::deserialize(deserializer)?;
    u16::try_from(score)
        .ok()
        .filter(|score| *score <= 1000)
        .ok_or_else(|| {
            serde::de::Error::custom(format_args!(
                "`harness.oom_score_adj` must be from 0 to 1000, not {score}"
            ))
        })
}

/// Terminals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Terminal {
    /// The shell that a Terminal runs, instead of the user's own.
    pub shell: Option<String>,
}

impl Section for Terminal {
    const TABLE: Option<&'static str> = Some("terminal");
}

/// Cloning a repository to make it a Project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProjectClones {
    /// The directory that Steady clones repositories into.
    pub clone_dir: Option<String>,
}

impl Section for ProjectClones {
    const TABLE: Option<&'static str> = Some("project");
}

/// Where Projects are found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProjectRoots {
    /// The Project roots: directories whose git repositories become Projects by themselves.
    pub roots: Vec<ProjectRoot>,
}

impl Section for ProjectRoots {
    const TABLE: Option<&'static str> = Some("projects");
}

/// `[[projects.roots]]`: a Project root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectRoot {
    /// The directory.
    pub path: String,
    /// How many levels down to look for repositories.
    #[serde(default = "one_level", deserialize_with = "depth")]
    #[schemars(range(min = 1, max = 3))]
    pub depth: u8,
    /// What to leave out: paths from the directory, or glob patterns.
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn one_level() -> u8 {
    1
}

fn depth<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let depth = i64::deserialize(deserializer)?;
    u8::try_from(depth)
        .ok()
        .filter(|depth| (1..=3).contains(depth))
        .ok_or_else(|| {
            serde::de::Error::custom(format_args!("a depth is from 1 to 3, not {depth}"))
        })
}

/// Git.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Git {
    /// How often to fetch a repository while someone looks at its Project or a Thread in it.
    #[serde(deserialize_with = "interval")]
    pub fetch_interval: Span,
}

impl Section for Git {
    const TABLE: Option<&'static str> = Some("git");
}

impl Default for Git {
    fn default() -> Self {
        Self {
            fetch_interval: Span::from_secs(60),
        }
    }
}

/// Threads.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Threads {
    /// What becomes of a Pending message, which is sent while a Turn runs.
    pub follow_up: FollowUp,
    /// The Harness profile and model of a new Thread.
    #[schemars(extend("x-project" = "overridable"))]
    pub default_model: Option<DefaultModel>,
    /// How much a new Thread's agent may do without asking.
    #[schemars(schema_with = "access_level_schema", extend("x-project" = "overridable"))]
    pub default_access: AccessLevel,
    /// Where a new Thread works.
    #[schemars(extend("x-project" = "overridable"))]
    pub default_workspace: NewWorkspace,
    /// Go on by itself with a Turn that was cut off, such as by a restart of the machine, or when its
    /// Subagents were.
    #[schemars(extend("x-project" = "overridable"))]
    pub continue_after_interruption: bool,
}

impl Section for Threads {
    const TABLE: Option<&'static str> = Some("threads");
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            follow_up: FollowUp::Steer,
            default_model: None,
            default_access: AccessLevel::FullAccess,
            default_workspace: NewWorkspace::Checkout,
            continue_after_interruption: true,
        }
    }
}

fn access_level_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": "string", "enum": AccessLevel::ALL })
}

choices! {
    /// What becomes of a Pending message, which is sent while a Turn runs.
    FollowUp {
        /// The agent gets it at once, where its Harness can do that.
        Steer,
        /// It waits until the Turn ends.
        Queue,
    }

    /// Where a new Thread works.
    NewWorkspace {
        /// In the Project's own checkout.
        Checkout,
        /// In a new Worktree.
        Worktree,
    }
}

/// `threads.default_model`: what a new Thread runs on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DefaultModel {
    /// The Harness profile's slug.
    pub profile: String,
    /// The model, instead of the profile's own default.
    #[serde(default)]
    pub model: Option<String>,
    /// The model's options: `effort`, and the ones that its Harness offers. One that the Harness
    /// can't have is ignored.
    #[serde(default)]
    pub options: BTreeMap<String, OptionValue>,
}

/// The value of a model's option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, expecting = "expected a string, `true` or `false`")]
pub enum OptionValue {
    /// On or off.
    Switch(bool),
    /// One of the option's own values.
    Choice(String),
}

/// The text that Steady has a model write, such as titles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct TextGeneration {
    /// The Harness profile and model that write text for Steady, such as the titles of Threads.
    /// Without this, Steady picks a small model.
    #[schemars(extend("x-project" = "overridable"))]
    pub text_generation: Option<TextModel>,
}

impl Section for TextGeneration {
    const TABLE: Option<&'static str> = None;
}

/// `text_generation`: what writes text for Steady.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextModel {
    /// The Harness profile's slug.
    pub profile: String,
    /// The model, instead of the one Steady would pick.
    #[serde(default)]
    pub model: Option<String>,
}

/// The titles of Threads.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Titles {
    /// Give a Thread a title after its first Turn.
    pub auto: bool,
    /// Whether such a title may change later.
    pub refine: Refine,
}

impl Section for Titles {
    const TABLE: Option<&'static str> = Some("titles");
}

impl Default for Titles {
    fn default() -> Self {
        Self {
            auto: true,
            refine: Refine::Once,
        }
    }
}

choices! {
    /// Whether a title that Steady gave a Thread may change later.
    Refine {
        /// Once, when it no longer fits.
        Once,
        /// Never.
        Off,
    }
}

/// Archiving Threads by themselves.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Archive {
    /// Archive a Thread after this many days without activity.
    #[schemars(extend("x-project" = "overridable"))]
    pub after_days: u32,
    /// Archive a Thread when its pull request merges or closes.
    #[schemars(extend("x-project" = "overridable"))]
    pub on_pr_close: bool,
}

impl Section for Archive {
    const TABLE: Option<&'static str> = Some("archive");
}

impl Default for Archive {
    fn default() -> Self {
        Self {
            after_days: 7,
            on_pr_close: true,
        }
    }
}

/// Worktrees.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Worktree {
    /// The directory that Worktrees go in, instead of Steady's own.
    pub dir: Option<String>,
    /// What the names of new branches start with, before a `/`.
    #[schemars(extend("x-project" = "overridable"))]
    pub branch_prefix: String,
    /// Fetch the base branch before making a Worktree from it.
    #[schemars(extend("x-project" = "overridable"))]
    pub fetch_base: bool,
    /// Remove a Worktree once its Threads are done with it.
    #[schemars(extend("x-project" = "overridable"))]
    pub cleanup: bool,
    /// Remove a Worktree this many days after its Threads were archived.
    #[schemars(extend("x-project" = "overridable"))]
    pub cleanup_after_days: u32,
    /// The command that prepares a new Worktree, before the first Turn.
    #[schemars(extend("x-project" = "only"))]
    pub setup_command: Option<String>,
}

impl Section for Worktree {
    const TABLE: Option<&'static str> = Some("worktree");
}

impl Default for Worktree {
    fn default() -> Self {
        Self {
            dir: None,
            branch_prefix: "stead".to_owned(),
            fetch_base: true,
            cleanup: true,
            cleanup_after_days: 7,
            setup_command: None,
        }
    }
}

/// Usage and quota.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Usage {
    /// Where else to ask for quota, under names of your own.
    pub sources: BTreeMap<String, UsageSource>,
}

impl Section for Usage {
    const TABLE: Option<&'static str> = Some("usage");
}

/// `[usage.sources.<id>]`: a web address that reports quota.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct UsageSource {
    /// The address.
    pub url: String,
    /// Headers to send.
    #[serde(default, deserialize_with = "secrets")]
    #[schemars(extend("x-sensitive" = true))]
    pub headers: BTreeMap<String, SecretValue>,
    /// How often to ask.
    #[serde(default = "five_minutes", deserialize_with = "interval")]
    pub interval: Span,
}

fn five_minutes() -> Span {
    Span::from_secs(5 * 60)
}

/// Notifications, a switch for each kind.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Notifications {
    /// Something waits for you.
    pub needs_you: bool,
    /// A Turn finished.
    pub turn_finished: bool,
    /// A Thread failed.
    pub thread_failed: bool,
    /// A Thread went on after its usage limit reset.
    pub resumed_at_reset: bool,
    /// A workflow Run failed.
    pub run_failed: bool,
    /// A workflow Run finished.
    pub run_finished: bool,
    /// Also send notifications to a web address.
    pub webhook: Option<Webhook>,
}

impl Section for Notifications {
    const TABLE: Option<&'static str> = Some("notifications");
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            needs_you: true,
            turn_finished: true,
            thread_failed: true,
            resumed_at_reset: false,
            run_failed: true,
            run_finished: false,
            webhook: None,
        }
    }
}

impl Notifications {
    /// Whether the switch for `kind` is on.
    pub fn is_on(&self, kind: NotificationKind) -> bool {
        match kind {
            NotificationKind::NeedsYou => self.needs_you,
            NotificationKind::TurnFinished => self.turn_finished,
            NotificationKind::ThreadFailed => self.thread_failed,
            NotificationKind::ResumedAtReset => self.resumed_at_reset,
            NotificationKind::RunFailed => self.run_failed,
            NotificationKind::RunFinished => self.run_finished,
        }
    }
}

/// `[notifications.webhook]`: a web address that gets notifications too.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct Webhook {
    /// The address.
    pub url: String,
    /// What to send it.
    #[serde(default = "json_format")]
    pub format: WebhookFormat,
    /// Headers to send.
    #[serde(default, deserialize_with = "secrets")]
    #[schemars(extend("x-sensitive" = true))]
    pub headers: BTreeMap<String, SecretValue>,
    /// The kinds of notification to send, whatever the switches for the kinds say.
    #[serde(default = "webhook_kinds")]
    pub kinds: Vec<NotificationKind>,
    /// Send only what still waits for you after this long.
    #[serde(default)]
    pub delay: Option<Span>,
    /// Include the start of the agent's last message.
    #[serde(default)]
    pub include_snippet: bool,
}

fn json_format() -> WebhookFormat {
    WebhookFormat::Json
}

fn webhook_kinds() -> Vec<NotificationKind> {
    vec![NotificationKind::NeedsYou, NotificationKind::RunFailed]
}

choices! {
    /// What a webhook is sent.
    WebhookFormat {
        /// Stead's own JSON.
        Json,
        /// What ntfy takes.
        Ntfy,
    }

    /// A kind of notification.
    NotificationKind {
        /// Something waits for you.
        NeedsYou,
        /// A Turn finished.
        TurnFinished,
        /// A Thread failed.
        ThreadFailed,
        /// A Thread went on after its usage limit reset.
        ResumedAtReset,
        /// A workflow Run failed.
        RunFailed,
        /// A workflow Run finished.
        RunFinished,
    }
}

/// Workflows.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Workflows {
    /// Run Workflows, fire Triggers, and allow new Runs to start.
    pub enabled: bool,
    /// Type-check Workflows with `tsc --noEmit` before activating a new version.
    pub typecheck: bool,
    /// Path to the `tsc` binary to use for type-checking, instead of the bundled one.
    pub tsc: Option<String>,
    /// How long to wait before each retry of a paused Run whose Workflow sets no `resumeAfter`.
    pub resume_after: Vec<Span>,
}

impl Section for Workflows {
    const TABLE: Option<&'static str> = Some("workflows");
}

impl Default for Workflows {
    fn default() -> Self {
        Self {
            enabled: false,
            typecheck: true,
            tsc: None,
            resume_after: stead_engine::DEFAULT_RESUME_AFTER
                .into_iter()
                .map(Span)
                .collect(),
        }
    }
}

/// `[profiles.<slug>]`: a Harness profile.
// Serialized only for a fingerprint, since a value in `env` can be a credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Profile {
    /// The Harness it runs. Without this, the slug names it.
    pub harness: Option<String>,
    /// Its name, instead of the slug.
    pub name: Option<String>,
    /// Its color, one of the terminal's own.
    pub color: Option<AnsiColor>,
    /// Offer it for Threads.
    pub enabled: bool,
    /// The Harness's binary, instead of the one on PATH.
    pub binary_path: Option<String>,
    /// Arguments to add.
    pub args: Vec<String>,
    // Not `x-sensitive`: most are ordinary variables, which belong in the file. A client that
    // takes a credential for one stores it and sets a reference.
    /// Environment variables to set.
    #[serde(deserialize_with = "secrets")]
    pub env: BTreeMap<String, SecretValue>,
    /// The Harness's home directory, instead of its own default.
    pub home: Option<String>,
    /// Models to offer besides the ones the Harness lists.
    pub custom_models: Vec<String>,
    /// Models not to offer.
    pub hidden_models: Vec<String>,
    /// The models that come first, in this order.
    pub model_order: Vec<String>,
    /// The favorite models.
    pub favorite_models: Vec<String>,
    /// How Antigravity signs in.
    pub auth_method: Option<AgyAuth>,
    /// The Google Cloud project that Antigravity uses.
    pub gcp_project: Option<String>,
    /// The Google Cloud location that Antigravity uses.
    pub gcp_location: Option<String>,
    /// Antigravity's API key.
    #[schemars(extend("x-sensitive" = true))]
    pub api_key: Option<SecretValue>,
    /// The id of the sign-in method that an ACP Harness is asked for.
    pub auth_method_id: Option<String>,
    /// Whose usage it counts as.
    pub usage: ProfileUsage,
    /// MCP servers Stead provides to this profile.
    pub mcp: ProfileMcp,
    /// What Stead tells the agent.
    pub instructions: ProfileInstructions,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            harness: None,
            name: None,
            color: None,
            enabled: true,
            binary_path: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            home: None,
            custom_models: Vec::new(),
            hidden_models: Vec::new(),
            model_order: Vec::new(),
            favorite_models: Vec::new(),
            auth_method: None,
            gcp_project: None,
            gcp_location: None,
            api_key: None,
            auth_method_id: None,
            usage: ProfileUsage::default(),
            mcp: ProfileMcp::default(),
            instructions: ProfileInstructions::default(),
        }
    }
}

/// `[profiles.<slug>.usage]`: whose usage a Harness profile counts as.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProfileUsage {
    /// The billing account. Without this, profiles with the same Harness and home share one.
    pub account: Option<String>,
}

/// `[profiles.<slug>.mcp]`: MCP servers Stead provides to a Harness profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProfileMcp {
    /// Provide Stead's own MCP server alongside the profile's own MCP servers.
    pub stead: bool,
}

impl Default for ProfileMcp {
    fn default() -> Self {
        Self { stead: true }
    }
}

/// `[profiles.<slug>.instructions]`: what Stead tells the agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProfileInstructions {
    /// Tell the agent that it runs in Stead, and how to use it.
    pub stead: bool,
}

impl Default for ProfileInstructions {
    fn default() -> Self {
        Self { stead: true }
    }
}

choices! {
    /// How Antigravity signs in.
    AgyAuth {
        /// With a personal Google account.
        Personal,
        /// With a business account.
        Business,
        /// With an API key.
        ApiKey,
        /// Through Google Cloud's agent platform.
        AgentPlatform,
    }

    /// One of the terminal's own 16 colors.
    AnsiColor {
        /// Black.
        Black,
        /// Red.
        Red,
        /// Green.
        Green,
        /// Yellow.
        Yellow,
        /// Blue.
        Blue,
        /// Magenta.
        Magenta,
        /// Cyan.
        Cyan,
        /// White.
        White,
        /// Bright black.
        BrightBlack,
        /// Bright red.
        BrightRed,
        /// Bright green.
        BrightGreen,
        /// Bright yellow.
        BrightYellow,
        /// Bright blue.
        BrightBlue,
        /// Bright magenta.
        BrightMagenta,
        /// Bright cyan.
        BrightCyan,
        /// Bright white.
        BrightWhite,
    }
}
