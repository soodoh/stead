//! `config.toml` and `client-state.json`: text in, settings or a typed error out, and what an
//! edit leaves in the file.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use stead_cli::config::{
    ClientFiles, ClientState, ClientStateFile, Color, Config, ConfigError, ConfigFile, DiffLayout,
    Edit, EditError, Filters, LoadedConfig, PendingClick, ProjectKey, Segment, SegmentName,
    ThreadPanes, UsageFigure, Value, View, schema,
};
use stead_cli::geometry::Pane;
use stead_cli::keymap::Preset;
use stead_protocol::layout::{SplitDirection, TabId};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

/// A directory that goes when the test ends.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "stead-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).expect("a new directory");
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn load(text: &str) -> LoadedConfig {
    text.parse().expect("it is a good config.toml")
}

fn refused(text: &str) -> ConfigError {
    text.parse::<LoadedConfig>().expect_err("it is refused")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).expect("the file is there")
}

/// Every setting outside `[keys]`, written out with the default that the tickets and the
/// prototypes give it.
const DEFAULTS: &str = r##"
confirm_destructive = true

[conversation]
thinking = "collapse"
tools = "group"
output = "inline"
output_lines = 5
subagents = "rows"
messages = "show"
finished = "fold"
motion = "full"

[diff]
layout = "unified"
ignore_whitespace = false
collapse = ["*.lock"]

[sidebar]
groups = ["drafts", "active", "archived"]
hide_tagged = []
show_new_thread = true
show_palette = true

[usage]
show = "left"

[new_thread]
zoxide = true

[terminal]
panel = "bottom"
edge = "tab"
osc52 = "write"
raise_command = []

[tabs]
icons = {}

[harness]
claude = { icon = "\uEC82", color = "#D97757" }
pi = { icon = "π", color = "#7AA2F7" }
agy = { icon = "\uF1A0", color = "#4285F4" }

[statusline]
style = "chips"
lines = [["model", "effort", "options", "mode", "usage", "context"], ["env", "workspace"]]

[mode_indicator]
position = "composer_border"
insert = { text = "INSERT", color = "green" }
normal = { text = "NORMAL", color = "blue" }
supervised = { text = "", color = "gray" }
accept_edits = { text = "⏵⏵ accept edits", color = "yellow" }
auto = { text = "⏵⏵ auto", color = "yellow" }
full_access = { text = "⚠ full access", color = "lightred" }
plan = { text = "⏸ plan", color = "lightcyan" }

[chips]
plain = false
commands = { icon = "\uF120", color = "blue" }
skills = { icon = "\uF0EB", color = "magenta" }
files = { icon = "\uF15B", color = "cyan" }
images = { icon = "\uF03E", color = "green" }

[keys]
preset = "vim"
"##;

#[test]
fn every_setting_has_its_default() {
    let written_out = load(DEFAULTS);
    assert_eq!(written_out.warnings, []);
    assert_eq!(load("").config, written_out.config);
    assert_eq!(LoadedConfig::default().config, written_out.config);
    assert_eq!(Config::default(), written_out.config);
}

#[test]
fn every_value_of_every_choice_is_accepted() {
    for (setting, values) in [
        ("conversation.thinking", "collapse show hide"),
        ("conversation.tools", "group list failed hide"),
        ("conversation.output", "inline panel hide"),
        ("conversation.subagents", "rows cards hide"),
        ("conversation.messages", "show hide"),
        ("conversation.finished", "fold keep_messages open"),
        ("conversation.motion", "full reduced off"),
        ("diff.layout", "unified split"),
        ("usage.show", "left used"),
        ("terminal.panel", "bottom right full"),
        ("terminal.edge", "tab wrap"),
        ("terminal.osc52", "write off"),
        ("statusline.style", "chips powerline plain"),
        (
            "mode_indicator.position",
            "composer_border composer_prefix statusline hidden",
        ),
        ("keys.preset", "vim emacs"),
    ] {
        let mut seen: Vec<Config> = Vec::new();
        for value in values.split(' ') {
            let loaded = load(&format!("{setting} = '{value}'"));
            assert_eq!(loaded.warnings, [], "{setting} = {value}");
            assert!(!seen.contains(&loaded.config), "{setting} = {value}");
            seen.push(loaded.config);
        }
        assert_eq!(seen[0], Config::default(), "{setting}'s first value");
        refused(&format!("{setting} = 'other'"));
    }
}

#[test]
fn a_part_of_a_look_leaves_the_rest_as_it_comes() {
    let config = load(
        "[harness]\nclaude.color = 'red'\ncodex = { icon = 'C', label = 'Codex' }\n\
         [mode_indicator]\nplan.text = 'PLAN'\n\
         [chips]\nskills.icon = '$'\nfiles.color = '208'",
    )
    .config;
    let defaults = Config::default();
    let red = Color(ratatui::style::Color::Red);
    assert_eq!(config.harness["claude"].color, Some(red));
    assert_eq!(
        config.harness["claude"].icon,
        defaults.harness["claude"].icon
    );
    assert_eq!(config.harness["codex"].label.as_deref(), Some("Codex"));
    assert_eq!(config.harness["pi"], defaults.harness["pi"]);
    assert_eq!(config.mode_indicator.plan.text, "PLAN");
    assert_eq!(
        config.mode_indicator.plan.color,
        defaults.mode_indicator.plan.color
    );
    assert_eq!(config.chips.skills.icon, "$");
    assert_eq!(config.chips.skills.color, defaults.chips.skills.color);
    assert_eq!(
        config.chips.files.color,
        Color(ratatui::style::Color::Indexed(208))
    );
    assert_eq!(config.chips.files.icon, defaults.chips.files.icon);
}

#[test]
fn a_segment_is_a_name_or_a_table() {
    let config = load(
        "[statusline]\nseparator = '|'\n\
         lines = [['vim', { segment = 'git', format = '{branch}', color = '#00ff00' }], []]",
    )
    .config;
    let git = Segment {
        segment: SegmentName::Git,
        format: Some("{branch}".to_owned()),
        color: Some(Color(ratatui::style::Color::Rgb(0, 255, 0))),
    };
    assert_eq!(
        config.statusline.lines,
        [vec![SegmentName::Vim.into(), git], vec![]]
    );
    assert_eq!(config.statusline.separator.as_deref(), Some("|"));
}

#[test]
fn settings_that_stead_does_not_know_are_only_warned_about() {
    let loaded = load(
        "activity_filter = 'zen'\n\
         [usage]\nshow = 'used'\ncolour = 'red'\n\
         [terminal]\npanel = 'right'\nshell = 'fish'\n\
         [harness.claude]\nsize = 3\n\
         [chips.files]\nshape = 'round'\n\
         [statusline]\nlines = [['git', { segment = 'env', bold = true }]]",
    );
    assert_eq!(loaded.config.usage.show, UsageFigure::Used);
    let warnings: Vec<String> = loaded.warnings.iter().map(ToString::to_string).collect();
    assert_eq!(
        warnings,
        [
            "unknown setting `activity_filter`",
            "unknown setting `usage.colour`",
            "unknown setting `terminal.shell`",
            "unknown setting `harness.claude.size`",
            "unknown setting `chips.files.shape`",
            "unknown setting `statusline.lines.0.1.bold`",
        ]
    );
}

#[test]
fn a_file_with_anything_wrong_is_refused_whole() {
    let wrong = [
        "[usage\nshow = 'used'",
        "[usage]\nshow = 'used'\nshow = 'left'",
        "[conversation]\nthinking = 'sometimes'",
        "[conversation]\noutput_lines = -1",
        "confirm_destructive = 'yes'",
        "[chips.files]\ncolor = 'bleu'",
        "[harness.claude]\ncolor = '#ééé'",
        "[sidebar]\ngroups = ['pinned']",
        "[statusline]\nlines = ['git']",
        "[statusline]\nlines = [['clock']]",
        "[statusline]\nlines = [[{ format = '{branch}' }]]",
        "[usage]\nshow = 'used'\n[keys.sidebar]\n'q' = 'frobnicate'",
        "[keys]\nprest = 'emacs'",
        "[usage]\nshow = 'used'\n[keys.sidebar]\n'Ctrl-j' = 'select_next'",
    ];
    let refusals: Vec<String> = wrong
        .iter()
        .map(|it| {
            let error = refused(it);
            let whole = error.to_string();
            let whole = whole.trim_end().replace('\n', "\n   ");
            format!("{it}\n=> {}\n=> {whole}\n", error.summary())
        })
        .collect();
    insta::assert_snapshot!("refusals", refusals.join("\n"));
}

#[test]
fn config_serializes_including_keys() {
    let loaded = load(
        r#"
[keys]
preset = "emacs"
[keys.global]
"prefix N" = "new_thread"
"C-q" = "none"
[keys.page]
"g" = "open_link"
[keys.page.usage]
"%" = "fold"
[[keys.command]]
key = "prefix g"
command = "lazygit"
"#,
    );
    let value = serde_json::to_value(&loaded.config).unwrap();
    assert_eq!(value["confirm_destructive"], true);
    assert_eq!(value["keys"]["preset"], "emacs");
    assert_eq!(value["keys"]["global"]["prefix N"], "new_thread");
    assert_eq!(value["keys"]["global"]["C-q"], "none");
    assert_eq!(value["keys"]["page"]["g"], "open_link");
    assert_eq!(value["keys"]["page"]["usage"]["%"], "fold");
    assert_eq!(value["keys"]["command"][0]["key"], "prefix g");
    assert_eq!(value["keys"]["command"][0]["command"], "lazygit");
}

#[test]
fn replace_swaps_whole_text_with_cas_and_validation() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    let mut file = ConfigFile::open(&path);

    let (missing, text) = file.read_text().unwrap();
    assert_eq!(text, "");
    // Leaving a missing file empty does not create it.
    file.replace(missing, "").unwrap();
    assert!(!path.exists());

    file.replace(missing, "[usage]\nshow = \"used\"\n").unwrap();
    assert_eq!(read(&path), "[usage]\nshow = \"used\"\n");
    assert_eq!(file.current().config.usage.show, UsageFigure::Used);

    let (base, text) = file.read_text().unwrap();
    assert_eq!(text, "[usage]\nshow = \"used\"\n");

    // Another writer changes the file before replace.
    fs::write(&path, "[usage]\nshow = \"left\"\n").unwrap();
    assert!(matches!(
        file.replace(base, "[usage]\nshow = \"used\"\n# stale\n"),
        Err(EditError::Conflict)
    ));
    assert_eq!(read(&path), "[usage]\nshow = \"left\"\n");

    // Bad TOML is refused without modifying disk.
    let (current, _) = file.read_text().unwrap();
    assert!(matches!(
        file.replace(current, "[usage\n"),
        Err(EditError::Refused(_))
    ));
    assert_eq!(read(&path), "[usage]\nshow = \"left\"\n");

    // Valid replacement succeeds and clears any prior error.
    fs::write(&path, "[usage\n").unwrap();
    let (broken, broken_text) = file.read_text().unwrap();
    assert_eq!(broken_text, "[usage\n");
    file.reload();
    assert!(file.error().is_some());
    file.replace(broken, "# fixed\n[diff]\nlayout = \"split\"\n")
        .unwrap();
    assert_eq!(file.error(), None);
    assert_eq!(read(&path), "# fixed\n[diff]\nlayout = \"split\"\n");
    assert_eq!(file.current().config.diff.layout, DiffLayout::Split);
}

#[test]
fn the_schema_has_every_section_and_its_defaults() {
    let schema = schema().to_value();
    let default = |section: &str| &schema["properties"][section]["default"];
    assert_eq!(default("confirm_destructive"), &json!(true));
    assert_eq!(default("conversation")["thinking"], "collapse");
    assert_eq!(default("diff")["collapse"], json!(["*.lock"]));
    assert_eq!(default("sidebar")["show_palette"], true);
    assert_eq!(default("usage"), &json!({ "show": "left" }));
    assert_eq!(default("new_thread"), &json!({ "zoxide": true }));
    assert_eq!(default("terminal")["raise_command"], json!([]));
    assert_eq!(default("tabs"), &json!({ "icons": {} }));
    assert_eq!(default("harness")["claude"]["color"], "#d97757");
    assert_eq!(
        default("statusline")["lines"][1],
        json!(["env", "workspace"])
    );
    assert_eq!(default("mode_indicator")["plan"]["color"], "lightcyan");
    assert_eq!(default("chips")["skills"]["color"], "magenta");
    assert!(schema["properties"]["keys"].is_object());

    // An editor that checks the file against it has to take what `stead` takes.
    assert!(schema.get("additionalProperties").is_none());
    assert!(schema.get("required").is_none());
    for definition in ["ChipInFile", "ModeLookInFile", "HarnessLook"] {
        let definition = &schema["$defs"][definition];
        assert!(definition["properties"]["color"].is_object());
        assert!(definition.get("required").is_none());
    }
}

#[test]
fn the_files_are_in_the_xdg_directories_or_stead_home() {
    let files = |vars: &[(&str, &str)]| {
        let vars: BTreeMap<_, _> = vars.iter().copied().collect();
        ClientFiles::resolve(|name| vars.get(name).map(Into::into))
    };
    let at = |config: &str, client_state: &str| ClientFiles {
        config: config.into(),
        client_state: client_state.into(),
    };
    let xdg = [
        ("HOME", "/h"),
        ("XDG_CONFIG_HOME", "/c"),
        ("XDG_STATE_HOME", "/s"),
    ];
    assert_eq!(
        files(&xdg).unwrap(),
        at("/c/stead/config.toml", "/s/stead/client-state.json")
    );
    assert_eq!(
        files(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")]).unwrap(),
        at(
            "/h/.config/stead/config.toml",
            "/h/.local/state/stead/client-state.json"
        )
    );
    assert_eq!(
        files(&[("STEAD_HOME", "/dev"), xdg[1], xdg[2]]).unwrap(),
        at("/dev/config/config.toml", "/dev/state/client-state.json")
    );
    files(&[xdg[1]]).expect_err("nothing says where the state goes");
}

#[test]
fn a_bad_version_keeps_the_last_good_one_until_the_file_is_mended() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    let mut file = ConfigFile::open(&path);
    assert_eq!(file.current().config, Config::default());
    assert_eq!(file.error(), None);
    assert!(!file.reload());

    let good = "[usage]\nshow = 'used'\n[keys]\npreset = 'emacs'\n";
    fs::write(&path, good).unwrap();
    assert!(file.reload());
    assert_eq!(file.current().keymap.preset(), Preset::Emacs);
    assert!(!file.reload());

    // Each changes `usage.show` too, which must not get through.
    for bad in [
        "[usage]\nshow = 'left'\n[diff",
        "[usage]\nshow = 'left'\n[keys.global]\n'A-n' = 'frobnicate'\n",
        "[usage]\nshow = 'left'\n[keys.global]\n'n' = 'new_thread'\n",
    ] {
        fs::write(&path, bad).unwrap();
        assert!(file.reload());
        assert_eq!(file.error(), Some(&refused(bad)));
        assert_eq!(file.current().config, load(good).config);
        assert_eq!(file.current().keymap.preset(), Preset::Emacs);
        assert!(!file.reload());
    }

    fs::write(&path, [0xff]).unwrap();
    assert!(file.reload());
    assert!(matches!(file.error(), Some(ConfigError::Unreadable(_))));
    assert_eq!(file.current().config, load(good).config);
    assert!(!file.reload());

    fs::write(&path, good).unwrap();
    assert!(file.reload());
    assert_eq!(file.error(), None);

    fs::remove_file(&path).unwrap();
    assert!(file.reload());
    assert_eq!(file.current().config, Config::default());
}

#[test]
fn a_file_that_is_bad_from_the_start_leaves_the_defaults() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    fs::write(&path, "[usage]\nshow = 'used'\n[diff").unwrap();
    let file = ConfigFile::open(&path);
    assert_eq!(file.current().config, Config::default());
    assert!(file.error().is_some());
}

#[test]
fn polling_notices_a_change_within_half_a_second() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    let mut file = ConfigFile::open(&path);
    let start = Instant::now();
    assert!(!file.poll(start));
    fs::write(&path, "usage.show = 'used'").unwrap();
    assert!(!file.poll(start + Duration::from_millis(499)));
    assert!(file.poll(start + Duration::from_millis(500)));
    assert_eq!(file.current().config.usage.show, UsageFigure::Used);
    assert!(!file.poll(start + Duration::from_secs(2)));
}

/// What the file says after `edits`.
fn edited(text: &str, edits: &[Edit]) -> String {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    fs::write(&path, text).unwrap();
    let mut file = ConfigFile::open(&path);
    file.edit(file.revision(), edits)
        .expect("the edit is written");
    let text = read(&path);
    assert_eq!(file.current().config, load(&text).config);
    assert!(!file.reload(), "it knows its own version");
    text
}

const COMMENTED: &str = "\
# My settings.

[usage] # The Usage page
# How much is gone.
show = 'used'   # not left

[terminal] # of a newer stead
shell = 'fish'

# Keys
[keys.sidebar]
'n' = 'new_thread'
";

#[test]
fn an_edit_keeps_comments_order_and_what_stead_does_not_know() {
    let text = edited(
        COMMENTED,
        &[
            Edit::set(["usage", "show"], "left"),
            Edit::set(["keys", "sidebar", "C-n"], "new_thread"),
            Edit::set(["conversation", "tools"], "list"),
            Edit::set(["conversation", "output_lines"], 8),
            Edit::set(["harness", "claude", "icon"], "C"),
            Edit::set(["confirm_destructive"], false),
            Edit::set(["keys", "preset"], "emacs"),
            Edit::set(["sidebar", "hide_tagged"], Value::from_iter(["a", "b"])),
        ],
    );
    insta::assert_snapshot!("edited", text);
}

#[test]
fn what_an_edit_adds_goes_below_the_comments_that_were_there() {
    let edits = [
        Edit::set(["confirm_destructive"], false),
        Edit::set(["harness", "pi", "icon"], "P"),
        Edit::set(["usage", "show"], "used"),
    ];
    let added = "[harness.pi]\nicon = \"P\"\n\n[usage]\nshow = \"used\"\n";
    assert_eq!(
        edited("# Mine.", &edits),
        format!("# Mine.\nconfirm_destructive = false\n\n{added}")
    );
    assert_eq!(
        edited(
            "# Mine.\n\n# Diffs\n[diff]\nlayout = 'split'\n# ignore_whitespace = true\n",
            &edits
        ),
        format!(
            "# Mine.\n\nconfirm_destructive = false\n\n# Diffs\n[diff]\nlayout = 'split'\n\
             # ignore_whitespace = true\n\n{added}"
        )
    );
}

#[test]
fn removing_a_setting_keeps_the_comments_above_it() {
    let show = || Edit::remove(["usage", "show"]);
    let gone = "[usage] # The Usage page\n# How much is gone.\n\n[terminal]";
    let text = edited(COMMENTED, &[show()]);
    assert_eq!(
        text,
        COMMENTED.replace(
            "[usage] # The Usage page\n# How much is gone.\nshow = 'used'   # not left\n\n[terminal]",
            gone
        )
    );

    let diff = "[diff]\n# one\nlayout = 'split'\n# two\nignore_whitespace = true # three\n";
    assert_eq!(
        edited(diff, &[Edit::remove(["diff", "layout"])]),
        "[diff]\n# one\n# two\nignore_whitespace = true # three\n"
    );
    assert_eq!(
        edited(diff, &[Edit::remove(["diff", "ignore_whitespace"])]),
        "[diff]\n# one\nlayout = 'split'\n# two\n"
    );
    assert_eq!(
        edited(
            "# top\nconfirm_destructive = false\n\n[usage]\nshow = 'used'\n",
            &[Edit::remove(["confirm_destructive"])]
        ),
        "# top\n\n[usage]\nshow = 'used'\n"
    );
    let dotted = "# one\nusage.show = 'used'\n# two\ndiff.layout = 'split'\n";
    assert_eq!(
        edited(dotted, &[show()]),
        "# one\n# two\ndiff.layout = 'split'\n"
    );

    let harness =
        "# top\n[harness]\n# why red\nclaude.color = 'red'\n# pi\n[harness.pi]\n# P\nicon = 'P'\n";
    assert_eq!(
        edited(harness, &[Edit::remove(["harness", "claude", "color"])]),
        harness.replace("claude.color = 'red'\n", "")
    );
    assert_eq!(
        edited(harness, &[Edit::remove(["harness", "pi"])]),
        "# top\n[harness]\n# why red\nclaude.color = 'red'\n# pi\n# P\n"
    );
    assert_eq!(
        edited(harness, &[Edit::remove(["harness"])]),
        "# top\n# why red\n# pi\n# P\n"
    );
    let commands = "# git\n[[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'\n";
    assert_eq!(
        edited(commands, &[Edit::remove(["keys", "command"])]),
        "# git\n"
    );

    // Nothing to remove.
    for path in [&["usage", "other"][..], &["diff", "layout"], &["chips"]] {
        assert_eq!(
            edited(COMMENTED, &[Edit::remove(path.iter().copied())]),
            COMMENTED
        );
    }
}

/// Dotted keys whose order says which comment they belong to.
const INTERLEAVED: &str = "\
diff.layout = 'split' # side by side
# Usage
usage.show = 'used'
# White space
diff.ignore_whitespace = true

[harness]
# icons
claude.icon = 'C'
pi.icon = 'P'
# colors
claude.color = 'red'
pi.color = 'blue'

[chips]
files = { icon = 'F', color = 'red' }
";

#[test]
fn an_edit_leaves_interleaved_dotted_keys_where_they_are() {
    for (edit, before, after) in [
        (
            Edit::set(["usage", "show"], "left"),
            "usage.show = 'used'\n",
            "usage.show = \"left\"\n",
        ),
        (
            Edit::set(["harness", "claude", "icon"], "c"),
            "claude.icon = 'C'\n",
            "claude.icon = \"c\"\n",
        ),
        (
            Edit::set(["harness", "claude", "label"], "Claude"),
            "claude.color = 'red'\n",
            "claude.color = 'red'\nclaude.label = \"Claude\"\n",
        ),
        (
            Edit::set(["harness", "agy", "icon"], "A"),
            "pi.color = 'blue'\n",
            "pi.color = 'blue'\n\u{0}",
        ),
        (
            Edit::set(["confirm_destructive"], false),
            "diff.ignore_whitespace = true\n",
            "diff.ignore_whitespace = true\nconfirm_destructive = false\n",
        ),
        (
            Edit::set(["chips", "plain"], true),
            "color = 'red' }\n",
            "color = 'red' }\nplain = true\n",
        ),
        (
            Edit::set(["chips", "files", "color"], "blue"),
            "color = 'red' }",
            "color = \"blue\" }",
        ),
        (
            Edit::remove(["chips", "files", "icon"]),
            "{ icon = 'F', color",
            "{ color",
        ),
        (
            Edit::remove(["chips", "files", "color"]),
            "'F', color = 'red' }",
            "'F' }",
        ),
    ] {
        assert_eq!(INTERLEAVED.matches(before).count(), 1, "{before}");
        // A table that isn't there yet goes to the end.
        let expected = match after.strip_suffix('\u{0}') {
            Some(_) => format!("{INTERLEAVED}\n[harness.agy]\nicon = \"A\"\n"),
            None => INTERLEAVED.replace(before, after),
        };
        assert_eq!(edited(INTERLEAVED, &[edit]), expected);
    }
}

#[test]
fn a_header_for_a_table_that_only_has_subtables_leaves_the_files_own_comment_on_top() {
    let text = "# My settings.\n\n[keys.sidebar]\n'n' = 'new_thread'\n";
    assert_eq!(
        edited(text, &[Edit::set(["keys", "preset"], "emacs")]),
        format!("{text}\n[keys]\npreset = \"emacs\"\n")
    );
}

#[test]
fn a_setting_that_was_removed_comes_back_below_its_comment() {
    let edits = [
        Edit::remove(["usage", "show"]),
        Edit::set(["usage", "show"], "left"),
    ];
    assert_eq!(
        edited(COMMENTED, &edits),
        COMMENTED.replace("show = 'used'   # not left", "show = \"left\"")
    );
    // This comment is the next table's.
    assert_eq!(
        edited("[usage]\n# Diffs\n[diff]\n", &edits),
        "[usage]\nshow = \"left\"\n# Diffs\n[diff]\n"
    );
}

#[test]
fn a_value_can_take_the_place_of_a_table() {
    let show: Value = "{ show = 'left' }".parse().unwrap();
    let edits = [
        Edit::set(["usage"], show),
        Edit::set(["diff", "layout"], "split"),
    ];
    for text in ["[usage]\nshow = 'used'\n", "usage.show = 'used'\n"] {
        assert_eq!(
            edited(text, &edits),
            "usage = { show = 'left' }\n\n[diff]\nlayout = \"split\"\n"
        );
    }
}

/// Three commands, each with a comment of its own.
const COMMANDS: &str = "\
# git
[[keys.command]]
key = 'prefix g'   # g for git
command = 'lazygit'

# The machine
[[keys.command]]
key = 'prefix y'
command = 'htop'
on_exit = 'keep'

# Notes
[[keys.command]]
key = 'prefix u'
command = 'notes'
";

/// `keys.command` with these commands, as `[key, command]` or with an `on_exit` too.
fn commands(commands: &[&[&str]]) -> Edit {
    let entries = commands.iter().map(|command| {
        let names = ["key", "command", "on_exit"];
        let entry = names.iter().zip(command.iter());
        entry.map(|(name, it)| (*name, *it)).collect::<Value>()
    });
    Edit::set(["keys", "command"], Value::from_iter(entries))
}

const GIT: &[&str] = &["prefix g", "lazygit"];
const TOP: &[&str] = &["prefix y", "htop", "keep"];
const NOTES: &[&str] = &["prefix u", "notes"];

#[test]
fn an_entry_of_an_array_of_tables_changes_on_its_own() {
    let btop: &[&str] = &["prefix y", "btop", "keep"];
    assert_eq!(
        edited(COMMANDS, &[commands(&[GIT, btop, NOTES])]),
        COMMANDS.replace("'htop'", "\"btop\"")
    );
    let closing: &[&str] = &["prefix y", "htop"];
    assert_eq!(
        edited(COMMANDS, &[commands(&[GIT, closing, NOTES])]),
        COMMANDS.replace("on_exit = 'keep'\n", "")
    );
    let kept: &[&str] = &["prefix g", "lazygit", "keep"];
    assert_eq!(
        edited(COMMANDS, &[commands(&[kept, TOP, NOTES])]),
        COMMANDS.replace("'lazygit'\n", "'lazygit'\non_exit = \"keep\"\n")
    );
}

#[test]
fn entries_of_an_array_of_tables_come_and_go_without_the_others() {
    assert_eq!(
        edited(COMMANDS, &[commands(&[GIT, NOTES])]),
        COMMANDS.replace(
            "[[keys.command]]\nkey = 'prefix y'\ncommand = 'htop'\non_exit = 'keep'\n",
            ""
        )
    );
    let top: &[&str] = &["prefix m", "btop"];
    assert_eq!(
        edited(COMMANDS, &[commands(&[GIT, TOP, NOTES, top])]),
        format!("{COMMANDS}\n[[keys.command]]\nkey = \"prefix m\"\ncommand = \"btop\"\n")
    );
    let none = Edit::set(["keys", "command"], Value::from_iter(Vec::<Value>::new()));
    let comments = "# git\n\n# The machine\n\n# Notes\n";
    assert_eq!(edited(COMMANDS, &[none]), comments);
}

#[test]
fn an_edit_works_on_inline_and_dotted_tables() {
    assert_eq!(
        edited(
            "usage = { show = 'used' } # here\ndiff.layout = 'split'\n",
            &[
                Edit::set(["usage", "show"], "left"),
                Edit::set(["diff", "ignore_whitespace"], true),
            ]
        ),
        "usage = { show = \"left\" } # here\ndiff.layout = 'split'\ndiff.ignore_whitespace = true\n"
    );
}

#[test]
fn an_edit_removes_from_an_inline_table() {
    for (text, left) in [
        ("usage = { show = 'used' } # here\n", "usage = { } # here\n"),
        (
            "[chips]\nfiles = {\n  # F\n  icon = 'F' # f\n}\n",
            "[chips]\nfiles = { # f\n}\n",
        ),
    ] {
        let edits = [
            Edit::remove(["usage", "show"]),
            Edit::remove(["chips", "files", "icon"]),
        ];
        assert_eq!(edited(text, &edits), left);
    }
}

#[test]
fn an_edit_keeps_the_order_in_an_inline_table() {
    let text = "harness = { pi.icon = 'P', claude.icon = 'C', pi.color = 'red', }\nchips = {}\n";
    let edits = [
        Edit::set(["harness", "claude", "color"], "blue"),
        Edit::set(["harness", "agy", "icon"], "A"),
        Edit::set(["chips", "files", "icon"], "F"),
        Edit::remove(["harness", "pi"]),
    ];
    assert_eq!(
        edited(text, &edits[..3]),
        "harness = { pi.icon = 'P', claude.icon = 'C', claude.color = \"blue\", \
         pi.color = 'red', agy.icon = \"A\", }\nchips = { files.icon = \"F\" }\n"
    );
    assert_eq!(
        edited(text, &edits[3..]),
        "harness = { claude.icon = 'C', }\nchips = {}\n"
    );
}

#[test]
fn an_edit_keeps_line_endings_and_the_byte_order_mark() {
    let text = "\u{feff}# Mine.\r\n\r\n[usage]\r\n# A\r\nshow = 'used'\r\n";
    let edits = [
        Edit::remove(["usage", "show"]),
        Edit::set(["diff", "layout"], "split"),
    ];
    assert_eq!(
        edited(text, &edits),
        "\u{feff}# Mine.\r\n\r\n[usage]\r\n# A\r\n\r\n[diff]\r\nlayout = \"split\"\r\n"
    );
    // Even where they differ.
    let used = [Edit::set(["usage", "show"], "left")];
    assert_eq!(
        edited("# A\r\n# B\nusage.show = 'used'\r\n", &used),
        "# A\r\n# B\nusage.show = \"left\"\r\n"
    );
}

#[test]
fn an_edit_for_another_version_is_a_conflict() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    let mut file = ConfigFile::open(&path);
    let used = [Edit::set(["usage", "show"], "used")];

    // The file came to be after it was looked at.
    let missing = file.revision();
    fs::write(&path, "").unwrap();
    assert!(matches!(
        file.edit(missing, &used),
        Err(EditError::Conflict)
    ));
    assert_eq!(read(&path), "");

    file.reload();
    let empty = file.revision();
    fs::write(&path, "# mine\n").unwrap();
    assert!(matches!(file.edit(empty, &used), Err(EditError::Conflict)));
    assert_eq!(read(&path), "# mine\n");
    assert_eq!(file.current().config, Config::default());

    assert!(file.reload());
    file.edit(file.revision(), &used)
        .expect("it is the version on disk");
    assert!(read(&path).starts_with("# mine\n"));
    assert_eq!(file.current().config.usage.show, UsageFigure::Used);
}

#[test]
fn of_two_steads_that_edit_the_same_version_one_wins() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    fs::write(&path, "").unwrap();
    let file = ConfigFile::open(&path);
    let written: usize = std::thread::scope(|scope| {
        let editors: Vec<_> = (0..8)
            .map(|lines| {
                let mut file = file.clone();
                let edit = Edit::set(["conversation", "output_lines"], lines);
                scope.spawn(move || file.edit(file.revision(), &[edit]).is_ok())
            })
            .collect();
        editors
            .into_iter()
            .map(|editor| usize::from(editor.join().unwrap()))
            .sum()
    });
    assert_eq!(written, 1);
}

#[test]
fn an_edit_that_would_be_refused_is_not_written() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    fs::write(&path, COMMENTED).unwrap();
    let mut file = ConfigFile::open(&path);
    let revision = file.revision();
    for edit in [
        Edit::set(["usage", "show"], "most"),
        Edit::set(["keys", "global", "n"], "new_thread"),
    ] {
        let edits = [Edit::set(["diff", "layout"], "split"), edit];
        let result = file.edit(revision, &edits);
        assert!(matches!(result, Err(EditError::Refused(_))), "{result:?}");
    }
    let not_a_table = file.edit(revision, &[Edit::set(["usage", "show", "more"], 1)]);
    assert!(matches!(not_a_table, Err(EditError::NotATable(path)) if path == "usage.show"));
    assert_eq!(read(&path), COMMENTED);
    assert_eq!(file.current().config, load(COMMENTED).config);
}

#[test]
fn an_edit_can_mend_a_refused_file_but_not_one_that_is_not_toml() {
    let directory = Directory::new();
    let path = directory.join("config.toml");
    fs::write(&path, "usage.show = 'most'\n").unwrap();
    let mut file = ConfigFile::open(&path);
    assert!(file.error().is_some());
    let other = file.edit(file.revision(), &[Edit::set(["diff", "layout"], "split")]);
    assert!(matches!(other, Err(EditError::Refused(_))));
    let used = [Edit::set(["usage", "show"], "used")];
    file.edit(file.revision(), &used)
        .expect("that was the mistake");
    assert_eq!(file.error(), None);
    assert_eq!(read(&path), "usage.show = \"used\"\n");

    fs::write(&path, "[usage\n").unwrap();
    file.reload();
    let Err(EditError::Refused(error)) = file.edit(file.revision(), &used) else {
        panic!("it isn't TOML");
    };
    assert_eq!(Some(&error), file.error());
    assert_eq!(read(&path), "[usage\n");
}

#[test]
fn an_edit_makes_the_file_and_its_directory() {
    let directory = Directory::new();
    let path = directory.join("a/b/config.toml");
    let mut file = ConfigFile::open(&path);
    file.edit(file.revision(), &[Edit::remove(["usage", "show"])])
        .expect("there is nothing to do");
    assert!(!path.exists());
    file.edit(file.revision(), &[Edit::set(["usage", "show"], "used")])
        .expect("the directory is made");
    assert_eq!(read(&path), "[usage]\nshow = \"used\"\n");
}

#[test]
fn an_edit_goes_through_a_link_and_keeps_the_mode() {
    let directory = Directory::new();
    let (link, dotfile) = (directory.join("config.toml"), directory.join("dotfile"));
    fs::write(&dotfile, "").unwrap();
    fs::set_permissions(&dotfile, fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&dotfile, &link).unwrap();
    let mut file = ConfigFile::open(&link);
    file.edit(file.revision(), &[Edit::set(["usage", "show"], "used")])
        .unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(read(&dotfile), "[usage]\nshow = \"used\"\n");
    let mode = fs::metadata(&dotfile).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
    let left = fs::read_dir(&directory.0).unwrap().count();
    assert_eq!(left, 2, "no unfinished file stays behind");

    // The link was there first.
    fs::remove_file(&dotfile).unwrap();
    file.reload();
    file.edit(file.revision(), &[Edit::set(["usage", "show"], "used")])
        .unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(read(&dotfile), "[usage]\nshow = \"used\"\n");
}

fn terminal(id: &str) -> Pane {
    Pane::Terminal(TerminalId::new(id))
}

fn client_state() -> ClientState {
    let environment_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let project = ProjectKey::One {
        environment_id,
        project_id: "stead".to_owned(),
    };
    let thread = View::Thread {
        environment_id,
        thread_id: ThreadId::new("thread-1"),
    };
    let mut panes = ThreadPanes {
        conversation_side: Some(SplitDirection::Beside),
        ..ThreadPanes::default()
    };
    panes.focus(None, terminal("trm_1"));
    panes.focus(Some(TabId::new("tab_1")), terminal("trm_2"));
    panes.zoomed = Some(terminal("trm_2"));
    panes.focus(Some(TabId::new("tab_1")), terminal("trm_3"));
    ClientState {
        folds: BTreeMap::from([("archived".to_owned(), false)]),
        page_tabs: BTreeMap::from([("usage".to_owned(), "cost_and_tokens".to_owned())]),
        page_filters: BTreeMap::from([(
            "runs".to_owned(),
            Filters {
                text: "triage".to_owned(),
                chosen: BTreeMap::from([(
                    "state".to_owned(),
                    BTreeSet::from(["held".to_owned(), "paused".to_owned()]),
                )]),
            },
        )]),
        last_project: Some(project.clone()),
        last_views: BTreeMap::from([(project, thread.clone()), (ProjectKey::All, View::NeedsYou)]),
        sidebar_hidden: true,
        thread_panes: BTreeMap::from([(ThreadId::new("thread-1"), panes)]),
        dismissed_suggestions: BTreeMap::from([(
            ThreadId::new("thread-1"),
            "Run the test suite".to_owned(),
        )]),
        hints_shown: BTreeSet::from(["option_as_alt".to_owned()]),
        welcome_done: true,
        focus_reports_seen: true,
        alt_chords_seen: true,
        pending_click: Some(PendingClick {
            view: thread,
            clicked_at: "2026-12-23T10:00:00.000Z".parse().unwrap(),
        }),
        other: BTreeMap::new(),
    }
}

#[test]
fn the_client_state_comes_back_as_it_was_saved() {
    let directory = Directory::new();
    let file = ClientStateFile::new(directory.join("state/client-state.json"));
    assert_eq!(file.load().unwrap(), ClientState::default());
    let saved = file.update(|state| *state = client_state()).unwrap();
    assert_eq!(saved, client_state());
    assert_eq!(file.load().unwrap(), client_state());
    insta::assert_snapshot!("client_state", read(file.path()));
}

#[test]
fn the_client_state_keeps_what_another_stead_wrote() {
    let directory = Directory::new();
    let file = ClientStateFile::new(directory.join("client-state.json"));
    fs::write(
        file.path(),
        // This one doesn't know the first View or side, and keeps its folds another way.
        r#"{
            "panes": { "side": "right" },
            "welcome_done": true,
            "folds": ["archived"],
            "last_views": {
                "01ARZ3NDEKTSV4RRFFQ69G5FAV/stead": { "kind": "terminal" },
                "all": { "kind": "usage" }
            },
            "thread_panes": {
                "thread-1": { "conversation_side": "above" },
                "thread-2": { "conversation_side": "beside", "active_tab": "tab_1" }
            }
        }"#,
    )
    .unwrap();
    std::thread::scope(|scope| {
        for hint in 0..8 {
            let file = file.clone();
            scope.spawn(move || {
                file.update(|state| {
                    state.hints_shown.insert(hint.to_string());
                })
                .unwrap();
            });
        }
    });
    let state = file.load().unwrap();
    assert!(state.welcome_done);
    assert!(state.folds.is_empty());
    assert_eq!(
        state.last_views,
        BTreeMap::from([(ProjectKey::All, View::Usage)])
    );
    let panes = ThreadPanes {
        active_tab: Some(TabId::new("tab_1")),
        conversation_side: Some(SplitDirection::Beside),
        ..ThreadPanes::default()
    };
    assert_eq!(
        state.thread_panes,
        BTreeMap::from([(ThreadId::new("thread-2"), panes)])
    );
    assert_eq!(state.hints_shown.len(), 8);
    assert_eq!(state.other["panes"], json!({ "side": "right" }));
}

#[test]
fn a_damaged_client_state_counts_as_none() {
    let directory = Directory::new();
    let file = ClientStateFile::new(directory.join("client-state.json"));
    for damaged in [&b"{ \"welcome_done\": tr"[..], b"[]", b"\xff"] {
        fs::write(file.path(), damaged).unwrap();
        assert_eq!(file.load().unwrap(), ClientState::default());
    }
    file.update(|state| state.sidebar_hidden = true).unwrap();
    assert!(file.load().unwrap().sidebar_hidden);
}
