//! What a Tab is called in the bottom bar: the format that `[tabs]` in `config.toml` says, filled
//! in with what is known of the Tab.

use crate::config::{TabPreset, Tabs};
use crate::text::{one_line, truncate, truncate_start};

/// The format without `tabs.format` and `tabs.preset`.
const DEFAULT_FORMAT: &str = "{index} {process}";

/// The most that a title has of a Tab's name or of a program's.
const PROCESS_WIDTH: usize = 16;

/// The most that a title has of a directory.
const CWD_WIDTH: usize = 24;

/// The conversation Tab's name in the icon table.
const CONVERSATION: &str = "conversation";

/// nf-md-message_text_outline
const CONVERSATION_ICON: &str = "\u{f036a}";

/// nf-cod-terminal, for a shell.
const SHELL_ICON: &str = "\u{ea85}";

/// nf-md-run, for a program that has no icon of its own.
const OTHER_ICON: &str = "\u{f070e}";

/// The built-in icons, with the programs that have each. All are Nerd Fonts glyphs.
const ICONS: &[(&str, &[&str])] = &[
    // nf-linux-neovim
    ("\u{f36f}", &["nvim", "vim", "vi", "view", "vimdiff"]),
    // nf-md-pi
    ("\u{f03ff}", &["pi"]),
    // nf-cod-claude
    ("\u{ec82}", &["claude"]),
    // nf-cod-openai
    ("\u{ec81}", &["codex", "codex-acp"]),
    // nf-md-google
    ("\u{f02ad}", &["agy", "gemini"]),
    // nf-cod-copilot
    ("\u{ec1e}", &["copilot"]),
    // nf-md-robot, for the other Harnesses
    (
        "\u{f06a9}",
        &[
            "opencode",
            "grok",
            "freehand",
            "amp",
            "amp-acp",
            "cursor-agent",
            "muse",
            "kiro-cli",
            "fx",
            "devin",
            "droid",
            "kimi",
            "omp",
        ],
    ),
    // nf-md-web
    (
        "\u{f059f}",
        &["terminal-browser", "w3m", "lynx", "carbonyl"],
    ),
    // nf-md-git
    ("\u{f02a2}", &["git", "lazygit", "tig", "gitui"]),
    // nf-md-github
    ("\u{f02a4}", &["gh"]),
    // nf-md-ssh
    (
        "\u{f08c0}",
        &["ssh", "mosh", "mosh-client", "autossh", "et"],
    ),
    // nf-md-docker
    (
        "\u{f0868}",
        &[
            "docker",
            "docker-compose",
            "colima",
            "lima",
            "limactl",
            "podman",
            "lazydocker",
        ],
    ),
    // nf-md-microsoft_azure
    ("\u{f0805}", &["az"]),
    // nf-md-kubernetes
    ("\u{f10fe}", &["kubectl", "k9s", "helm", "kubectx", "stern"]),
    // nf-md-cloud
    ("\u{f015f}", &["aws", "gcloud", "doctl", "flyctl", "fly"]),
    // nf-md-terraform
    ("\u{f1062}", &["terraform", "tofu", "terragrunt"]),
    // nf-md-monitor_dashboard
    (
        "\u{f0a07}",
        &["btop", "htop", "top", "btm", "gotop", "glances", "nvtop"],
    ),
    // nf-md-language_python
    (
        "\u{f0320}",
        &["python", "ipython", "uv", "uvx", "pip", "pip3", "poetry"],
    ),
    // nf-dev-bun
    ("\u{e76f}", &["bun", "bunx"]),
    // nf-md-nodejs
    (
        "\u{f0399}",
        &["node", "npm", "npx", "yarn", "pnpm", "corepack", "tsx"],
    ),
    // nf-dev-rust
    (
        "\u{e7a8}",
        &[
            "cargo",
            "rustc",
            "rustup",
            "bacon",
            "cargo-nextest",
            "cargo-watch",
        ],
    ),
    // nf-md-language_go
    ("\u{f07d3}", &["go", "gopls", "air"]),
    // nf-md-language_ruby
    ("\u{f0d2d}", &["ruby", "irb", "bundle", "rails", "rake"]),
    // nf-md-language_lua
    ("\u{f08b1}", &["lua", "luajit"]),
    // nf-md-language_java
    ("\u{f0b37}", &["java", "gradle", "mvn", "kotlin"]),
    // nf-md-language_typescript
    ("\u{f06e6}", &["deno", "tsc"]),
    // nf-md-test_tube
    ("\u{f0668}", &["pytest", "jest", "vitest", "playwright"]),
    // nf-md-hammer
    (
        "\u{f08ea}",
        &["make", "just", "cmake", "ninja", "mise", "task"],
    ),
    // nf-md-sync
    ("\u{f04e6}", &["watchexec", "entr", "watchman"]),
    // nf-md-database
    (
        "\u{f01bc}",
        &[
            "psql",
            "pgcli",
            "mysql",
            "mycli",
            "sqlite3",
            "litecli",
            "redis-cli",
            "mongosh",
            "usql",
            "duckdb",
        ],
    ),
    // nf-md-folder_open
    ("\u{f0770}", &["yazi", "ranger", "lf", "nnn", "broot", "mc"]),
    // nf-md-file_eye
    (
        "\u{f0dca}",
        &["less", "more", "bat", "man", "tail", "journalctl", "delta"],
    ),
    // nf-md-file_document
    (
        "\u{f0219}",
        &["hx", "helix", "emacs", "nano", "micro", "kak"],
    ),
    // nf-md-nix
    (
        "\u{f1105}",
        &[
            "nix",
            "nix-shell",
            "nix-build",
            "home-manager",
            "darwin-rebuild",
            "nixos-rebuild",
        ],
    ),
    (
        SHELL_ICON,
        &[
            "shell", "fish", "bash", "zsh", "sh", "dash", "ksh", "tcsh", "nu", "elvish", "xonsh",
        ],
    ),
];

/// What a title is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown<'a> {
    /// The conversation's Tab.
    Conversation {
        /// The directory the Thread runs in.
        cwd: &'a str,
    },
    /// A terminal Tab, with what is known of the Terminal in its focused Pane.
    Terminal {
        /// The Tab's own name, if it was renamed.
        name: Option<&'a str>,
        /// The name of the foreground program, if it is known.
        program: Option<&'a str>,
        /// The directory the Terminal is in.
        cwd: &'a str,
    },
    /// A Tab of a kind that this `stead` doesn't know.
    Unknown,
}

/// The title of the Tab with this number, counted from 1. `home` is the user's home directory,
/// which shows as `~`.
pub fn title(tabs: &Tabs, index: usize, tab: Shown<'_>, home: Option<&str>) -> String {
    let format = tabs.format.as_deref().unwrap_or(match tabs.preset {
        None => DEFAULT_FORMAT,
        Some(TabPreset::Compact) => "{icon}",
        Some(TabPreset::IconAndName) => "{icon} {process}",
        Some(TabPreset::Full) => "{index} {icon} {process} {cwd}",
    });
    let (icon, process, cwd) = match tab {
        Shown::Conversation { cwd } => {
            let icon = tabs.icons.get(CONVERSATION);
            let icon = icon.map_or(CONVERSATION_ICON, String::as_str);
            // It has no program, so its icon is its name where the format has no other.
            let process = if format.contains("{icon}") { "" } else { icon };
            (icon, process, cwd)
        }
        Shown::Terminal { name, program, cwd } => {
            let program = program.unwrap_or("shell");
            (icon_of(tabs, program), name.unwrap_or(program), cwd)
        }
        Shown::Unknown => (OTHER_ICON, "Tab", ""),
    };
    let values = [
        ("{index}", index.to_string()),
        ("{icon}", one_line(icon)),
        ("{process}", truncate(&one_line(process), PROCESS_WIDTH)),
        (
            "{cwd}",
            truncate_start(&one_line(&abbreviated(cwd, home)), CWD_WIDTH),
        ),
    ];
    fill(&one_line(format), &values).trim().to_owned()
}

/// `format` with each placeholder replaced by its value. One without a value takes the space that
/// set it apart with it.
fn fill(format: &str, values: &[(&str, String)]) -> String {
    let mut filled = String::new();
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        filled.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some((placeholder, value)) = values.iter().find(|(it, _)| rest.starts_with(it)) else {
            filled.push('{');
            rest = &rest[1..];
            continue;
        };
        rest = &rest[placeholder.len()..];
        if value.is_empty() && (filled.is_empty() || filled.ends_with(' ')) {
            rest = rest.strip_prefix(' ').unwrap_or(rest);
        }
        filled.push_str(value);
    }
    filled + rest
}

/// The icon of a program: the file's, or else the built-in one.
fn icon_of<'a>(tabs: &'a Tabs, program: &str) -> &'a str {
    if let Some(icon) = tabs.icons.get(program) {
        return icon;
    }
    let mut name = program.trim_start_matches('-').to_lowercase();
    // Such as `python3.12`, which is Python to the file's icons too.
    if name.starts_with("python") {
        name = "python".to_owned();
    }
    if let Some(icon) = tabs.icons.get(&name) {
        return icon;
    }
    let built_in = ICONS
        .iter()
        .find(|(_, programs)| programs.contains(&name.as_str()));
    built_in.map_or(OTHER_ICON, |(icon, _)| icon)
}

/// `directory` with the home directory as `~`.
fn abbreviated(directory: &str, home: Option<&str>) -> String {
    let home = home.map(|home| home.trim_end_matches('/'));
    let rest = home
        .filter(|home| !home.is_empty())
        .and_then(|home| directory.strip_prefix(home));
    match rest {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => directory.to_owned(),
    }
}
