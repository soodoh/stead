//! Seam 3 of the tab titles: `[tabs]` in `config.toml` and what is known of a Tab in, its title
//! out.

use stead_cli::config::LoadedConfig;
use stead_cli::tab_title::{Shown, title};

const HOME: Option<&str> = Some("/home/ada");

/// nf-linux-neovim
const NEOVIM: &str = "\u{f36f}";

/// A terminal Tab whose focused Pane runs `nvim` in a directory under the home directory.
const EDITING: Shown<'static> = Shown::Terminal {
    name: None,
    program: Some("nvim"),
    cwd: "/home/ada/src/stead",
};

/// The title of the Tab with this number, under this `config.toml`.
fn titled(config: &str, index: usize, tab: Shown<'_>) -> String {
    let loaded: LoadedConfig = config.parse().expect("it is a good config.toml");
    assert_eq!(loaded.warnings, []);
    title(&loaded.config.tabs, index, tab, HOME)
}

#[test]
fn a_title_is_the_number_and_the_program_unless_the_file_says_otherwise() {
    assert_eq!(titled("", 2, EDITING), "2 nvim");
}

#[test]
fn each_preset_is_a_format_and_a_format_overrides_it() {
    for (config, expected) in [
        ("preset = 'compact'", NEOVIM.to_owned()),
        ("preset = 'icon + name'", format!("{NEOVIM} nvim")),
        ("preset = 'full'", format!("2 {NEOVIM} nvim ~/src/stead")),
        ("format = '{process}@{cwd}'", "nvim@~/src/stead".to_owned()),
        ("preset = 'full'\nformat = '[{index}]'", "[2]".to_owned()),
    ] {
        let config = format!("[tabs]\n{config}");
        assert_eq!(titled(&config, 2, EDITING), expected, "{config}");
    }
    "[tabs]\npreset = 'tiny'"
        .parse::<LoadedConfig>()
        .expect_err("there is no such preset");
}

#[test]
fn what_is_not_a_placeholder_stays_and_what_a_placeholder_becomes_is_not_read_again() {
    let config = "[tabs]\nformat = '{index}: {branch} {process} {'";
    let tab = Shown::Terminal {
        name: Some("{cwd}"),
        program: Some("nvim"),
        cwd: "/tmp",
    };
    assert_eq!(titled(config, 3, tab), "3: {branch} {cwd} {");
}

#[test]
fn a_renamed_tab_has_its_name_in_place_of_the_program() {
    let renamed = Shown::Terminal {
        name: Some("servers"),
        program: Some("nvim"),
        cwd: "/home/ada/src/stead",
    };
    assert_eq!(titled("", 2, renamed), "2 servers");
    let full = "[tabs]\npreset = 'full'";
    // The icon is still the program's.
    assert_eq!(
        titled(full, 2, renamed),
        format!("2 {NEOVIM} servers ~/src/stead")
    );
}

#[test]
fn the_home_directory_is_a_tilde() {
    let config = "[tabs]\nformat = '{cwd}'";
    for (cwd, expected) in [
        ("/home/ada", "~"),
        ("/home/ada/src", "~/src"),
        // Another directory that only starts the same.
        ("/home/adal/src", "/home/adal/src"),
        ("/srv/www", "/srv/www"),
        ("", ""),
    ] {
        let tab = Shown::Conversation { cwd };
        assert_eq!(titled(config, 1, tab), expected, "{cwd}");
    }
    let loaded: LoadedConfig = config.parse().unwrap();
    let tab = Shown::Conversation { cwd: "/home/ada" };
    for (home, expected) in [
        (None, "/home/ada"),
        (Some(""), "/home/ada"),
        (Some("/"), "/home/ada"),
        (Some("/home/ada/"), "~"),
    ] {
        let title = title(&loaded.config.tabs, 1, tab, home);
        assert_eq!(title, expected, "{home:?}");
    }
}

#[test]
fn a_long_name_is_cut_at_its_end_and_a_long_directory_at_its_start() {
    let tab = Shown::Terminal {
        name: Some("a name that goes on and on"),
        program: None,
        cwd: "/home/ada/work/clients/acme/repositories/stead",
    };
    let config = "[tabs]\nformat = '{process}|{cwd}'";
    assert_eq!(
        titled(config, 2, tab),
        "a name that goe…|…acme/repositories/stead"
    );
}

#[test]
fn the_conversations_tab_has_an_icon_for_a_name() {
    // nf-md-message_text_outline
    const MESSAGE: &str = "\u{f036a}";
    let tab = Shown::Conversation {
        cwd: "/home/ada/src/stead",
    };
    for (config, expected) in [
        ("", format!("1 {MESSAGE}")),
        ("[tabs]\npreset = 'compact'", MESSAGE.to_owned()),
        ("[tabs]\npreset = 'icon + name'", MESSAGE.to_owned()),
        (
            "[tabs]\npreset = 'full'",
            format!("1 {MESSAGE} ~/src/stead"),
        ),
        ("[tabs]\nicons = { conversation = 'C' }", "1 C".to_owned()),
    ] {
        assert_eq!(titled(config, 1, tab), expected, "{config}");
    }
}

/// The icon of a program that the focused Pane runs.
fn icon_of(config: &str, program: &str) -> String {
    let config = format!("{config}\n[tabs]\nformat = '{{icon}}'");
    let tab = Shown::Terminal {
        name: None,
        program: Some(program),
        cwd: "",
    };
    titled(&config, 2, tab)
}

#[test]
fn common_tools_and_the_harnesses_have_icons() {
    // The owner's herdr set.
    for (programs, icon) in [
        ("nvim vim vi view vimdiff", NEOVIM),
        ("pi", "\u{f03ff}"),
        ("claude", "\u{ec82}"),
        ("codex codex-acp", "\u{ec81}"),
        ("agy", "\u{f02ad}"),
        ("git lazygit tig gitui", "\u{f02a2}"),
        ("ssh mosh mosh-client autossh", "\u{f08c0}"),
        ("docker docker-compose podman", "\u{f0868}"),
        ("htop btop top", "\u{f0a07}"),
        ("python python3 python3.12 Python ipython uv", "\u{f0320}"),
        ("bun bunx", "\u{e76f}"),
        ("node npm npx pnpm yarn", "\u{f0399}"),
        ("fish bash zsh sh -zsh", "\u{ea85}"),
        // Common tools.
        ("cargo rustc", "\u{e7a8}"),
        ("make just", "\u{f08ea}"),
        ("yazi ranger", "\u{f0770}"),
        ("copilot", "\u{ec1e}"),
    ] {
        for program in programs.split(' ') {
            assert_eq!(icon_of("", program), icon, "{program}");
        }
    }
    let other = icon_of("", "some-program");
    assert_eq!(other, "\u{f070e}");
    // Every Harness's binary, by the names that the catalogue has.
    let harnesses = "claude pi agy gemini opencode copilot grok freehand amp amp-acp codex \
                     codex-acp cursor-agent muse kiro-cli fx devin droid kimi omp";
    for program in harnesses.split_whitespace() {
        assert_ne!(icon_of("", program), other, "{program}");
    }
}

#[test]
fn a_tab_without_a_program_is_a_shell() {
    let tab = Shown::Terminal {
        name: None,
        program: None,
        cwd: "",
    };
    let config = "[tabs]\npreset = 'icon + name'";
    assert_eq!(titled(config, 2, tab), "\u{ea85} shell");
}

#[test]
fn a_tab_of_an_unknown_kind_has_a_generic_title() {
    assert_eq!(titled("", 3, Shown::Unknown), "3 Tab");
    let full = "[tabs]\npreset = 'full'";
    assert_eq!(titled(full, 3, Shown::Unknown), "3 \u{f070e} Tab");
}

#[test]
fn the_files_icons_add_to_the_table_and_override_it() {
    let config = "[tabs.icons]\nnvim = 'V'\nzellij = 'Z'\npython3 = 'P'\nsh = ''";
    for (program, icon) in [
        ("nvim", "V"),
        ("zellij", "Z"),
        ("python3", "P"),
        ("python", "\u{f0320}"),
        ("vim", NEOVIM),
        ("sh", ""),
    ] {
        assert_eq!(icon_of(config, program), icon, "{program}");
    }
}

#[test]
fn control_characters_never_reach_a_title() {
    let config = "[tabs]\nformat = \"{process}\\t{cwd}\"\nicons = { x = \"a\\u001b[31mb\" }";
    let tab = Shown::Terminal {
        name: Some("one\ntwo\u{1b}]0;x\u{7}"),
        program: Some("x"),
        cwd: "/tmp/\u{7}a",
    };
    assert_eq!(titled(config, 2, tab), "one two /tmp/a");
    assert_eq!(icon_of("[tabs.icons]\nx = \"a\\u001b[31mb\"", "x"), "ab");
}

#[test]
fn an_icon_for_python_is_the_icon_of_its_versions_too() {
    let config = "[tabs.icons]\npython = 'P'\npython3 = 'T'";
    for (program, icon) in [
        ("python", "P"),
        ("python3.12", "P"),
        ("Python", "P"),
        // Its own entry is closer.
        ("python3", "T"),
    ] {
        assert_eq!(icon_of(config, program), icon, "{program}");
    }
}
