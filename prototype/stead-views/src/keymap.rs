//! PROTOTYPE keymap: one table of actions, two presets (vim default, emacs), user overrides
//! from TOML, and multi-key sequences. The `?` overlay is generated from this table, so it
//! always shows what is actually bound.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Ctx {
    Global,
    /// stead's own chords in the thread view and pages (not inside terminals).
    View,
    /// Space-leader (vim) / C-c (emacs) thread commands; active wherever plain keys aren't text.
    Leader,
    List,
    Sidebar,
    Timeline,
    /// Composer taking text: vim INSERT, or always in emacs.
    Compose,
    /// Composer in vim NORMAL: motions over the typed text.
    ComposeNormal,
    Queue,
    Picker,
    Options,
    Inbox,
    Settings,
    Diff,
    Subagent,
    Terminal,
}

impl Ctx {
    pub fn name(self) -> &'static str {
        match self {
            Ctx::Global => "global",
            Ctx::View => "view",
            Ctx::Leader => "leader",
            Ctx::List => "list",
            Ctx::Sidebar => "sidebar",
            Ctx::Timeline => "timeline",
            Ctx::Compose => "compose",
            Ctx::ComposeNormal => "compose_normal",
            Ctx::Queue => "queue",
            Ctx::Picker => "picker",
            Ctx::Options => "options",
            Ctx::Inbox => "needs_you",
            Ctx::Settings => "settings",
            Ctx::Diff => "diff",
            Ctx::Subagent => "subagent",
            Ctx::Terminal => "terminal",
        }
    }
    pub fn all() -> [Ctx; 16] {
        use Ctx::*;
        [Global, View, Leader, List, Sidebar, Timeline, Compose, ComposeNormal, Queue, Picker, Options, Inbox, Settings, Diff, Subagent, Terminal]
    }
    /// In text contexts, plain characters are typed, never bindings.
    pub fn is_text(self) -> bool {
        matches!(self, Ctx::Compose | Ctx::Picker)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Preset {
    Vim,
    Emacs,
}

pub struct Def {
    pub ctx: Ctx,
    pub id: &'static str,
    pub desc: &'static str,
    pub vim: &'static [&'static str],
    pub emacs: &'static [&'static str],
}

macro_rules! d {
    ($ctx:ident, $id:literal, $desc:literal, [$($v:literal),*], [$($e:literal),*]) => {
        Def { ctx: Ctx::$ctx, id: $id, desc: $desc, vim: &[$($v),*], emacs: &[$($e),*] }
    };
}

pub const DEFS: &[Def] = &[
    // global layer: Alt chords and the prefix key. They work everywhere, even mid-sentence and
    // (once stead draws terminals) inside a terminal, like herdr's or tmux's own keys.
    // vim: Alt chords (herdr/zellij style) + prefix C-Space (tmux style).
    // emacs: Meta is for editing, so prefix C-z only.
    d!(Global, "help", "Show keybindings", ["C-Space ?", "F1"], ["C-z ?", "F1"]),
    // threads and projects follow herdr's agents (A-S-j/k) and workspaces (A-S-h/l)
    d!(Global, "next_thread", "Next thread", ["A-J"], ["C-z n"]),
    d!(Global, "prev_thread", "Previous thread", ["A-K"], ["C-z p"]),
    d!(Global, "next_attention", "Next thread that needs you or finished", ["A-a"], ["C-z N"]),
    d!(Global, "prev_attention", "Previous thread that needs you or finished", ["A-A"], ["C-z P"]),
    d!(Global, "thread_n", "Thread 1-9 (sidebar order)", ["A-1", "A-2", "A-3", "A-4", "A-5", "A-6", "A-7", "A-8", "A-9", "C-Space 1", "C-Space 2", "C-Space 3", "C-Space 4", "C-Space 5", "C-Space 6", "C-Space 7", "C-Space 8", "C-Space 9"], ["C-z 1", "C-z 2", "C-z 3", "C-z 4", "C-z 5", "C-z 6", "C-z 7", "C-z 8", "C-z 9"]),
    d!(Global, "last_thread", "Last thread", ["C-Space l", "A-Tab"], ["C-z l"]),
    d!(Global, "threads", "Thread picker", ["A-w", "C-Space w"], ["C-z b"]),
    d!(Global, "new_thread", "New thread", ["A-n", "C-Space c"], ["C-z c"]),
    d!(Global, "sidebar", "Thread list: focus / back", ["A-b", "C-Space Space"], ["C-z Space"]),
    d!(Global, "toggle_sidebar", "Sidebar: hide / show", ["A-B", "C-Space b"], ["C-z C-b"]),
    d!(Global, "needs_you", "Needs you", ["A-i", "C-Space i"], ["C-z i"]),
    d!(Global, "prev_project", "Previous project", ["A-H", "C-Space ("], ["C-z ("]),
    d!(Global, "next_project", "Next project", ["A-L", "C-Space )"], ["C-z )"]),
    d!(Global, "projects", "Project picker", ["C-Space s"], ["C-z s"]),
    d!(Global, "edit_pending", "Edit the newest pending message (again: an older one)", ["A-Up", "C-Space u"], ["A-Up", "C-z u"]),
    d!(Global, "edit_pending_newer", "Edit a newer pending message, then back to the draft", ["A-Down", "C-Space U"], ["A-Down", "C-z U"]),
    d!(Global, "send_other", "Send the other way (queue or steer); empty: send the oldest queued now", ["A-Enter", "C-Enter", "C-Space q"], ["A-Enter", "C-Enter", "C-z q"]),
    d!(Global, "running", "Agents and background shells running", ["C-Space g"], ["C-z g"]),
    d!(Global, "options", "Thread options", ["C-Space o"], ["C-z o"]),
    // panes and tabs, herdr-style. Left/right at the edge of a tab moves to the next tab
    // when client.toml has `terminal.edge = "tab"` (the default); `"wrap"` cycles inside it.
    d!(Global, "pane_left", "Pane left (at the edge: previous tab, or wrap)", ["A-h", "C-Space Left"], ["C-z Left"]),
    d!(Global, "pane_down", "Pane down", ["A-j", "C-Space Down"], ["C-z Down"]),
    d!(Global, "pane_up", "Pane up", ["A-k", "C-Space Up"], ["C-z Up"]),
    d!(Global, "pane_right", "Pane right (at the edge: next tab, or wrap)", ["A-l", "C-Space Right"], ["C-z Right"]),
    d!(Global, "prev_tab", "Previous tab", ["C-Space p"], ["C-z C-p"]),
    d!(Global, "next_tab", "Next tab", ["C-Space n"], ["C-z C-n"]),
    d!(Global, "new_tab", "New terminal tab", ["A-t"], ["C-z t"]),
    d!(Global, "toggle_panel", "Terminal pane in the Conversation tab: show / hide", ["C-Space t"], ["C-z j"]),
    d!(Global, "split_right", "Split right (from the Conversation: terminal pane on the right)", ["A-v", "C-Space %"], ["C-z 3"]),
    d!(Global, "split_down", "Split down (from the Conversation: terminal pane below)", ["A-s", "C-Space \""], ["C-z 2"]),
    d!(Global, "close_split", "Close pane (ends its Terminal)", ["A-x", "C-Space x"], ["C-z 0"]),
    d!(Global, "zoom", "Zoom pane", ["C-Space z"], ["C-z z"]),
    d!(Global, "scroll_mode", "Copy mode", ["C-Space [", "C-Space Enter"], ["C-z ["]),
    d!(Global, "quick_select", "Quick select: label URLs, paths and hashes to copy", ["C-Space f"], ["C-z f"]),
    d!(Global, "edit_scrollback", "Open the scrollback in $EDITOR", ["C-Space E"], ["C-z E"]),
    d!(Global, "detach", "Quit stead (steady keeps everything running)", ["C-Space d"], ["C-z d"]),
    // thread view: stead's own chords, outside terminals
    d!(View, "palette", "Command palette", ["C-k", "C-p"], ["A-x"]),
    d!(View, "focus_timeline", "Focus the conversation", ["C-w k"], []),
    d!(View, "focus_composer", "Focus the composer", ["C-w j"], []),
    d!(View, "cycle_focus", "Next region", ["C-w w"], ["C-x o"]),
    d!(View, "options", "Thread options", ["C-o"], ["C-c o"]),
    d!(View, "cycle_mode", "Cycle mode (supervised → accept edits → plan)", ["S-Tab"], ["S-Tab"]),
    // C-c / C-d as in Claude Code: C-c leaves INSERT, then stops a running turn or clears the
    // composer, then asks for a second press to quit. C-d quits (twice) from an empty composer.
    d!(View, "ctrl_c", "Leave INSERT · stop the turn · clear · quit (press twice)", ["C-c"], []),
    d!(View, "ctrl_d", "Quit (press twice; empty composer)", ["C-d"], []),
    d!(View, "stop", "Stop the running turn", [], ["C-c C-s"]),
    d!(View, "quit", "Quit stead", ["C-q"], ["C-x C-c"]),
    // leader
    d!(Leader, "palette", "Command palette", ["Space Space"], []),
    d!(Leader, "model", "Pick model", ["Space m"], ["C-c m"]),
    d!(Leader, "effort", "Cycle effort", ["Space e"], ["C-c e"]),
    d!(Leader, "options", "Thread options", ["Space o"], []),
    d!(Leader, "toggle_sidebar", "Show/hide sidebar", ["Space b"], ["C-c b"]),
    d!(Leader, "toggle_diff", "Diff panel", ["Space d"], ["C-c d"]),
    d!(Leader, "toggle_terminal", "Terminal drawer", ["Space j"], ["C-c j"]),
    d!(Leader, "toggle_details", "Thread details", ["Space D"], ["C-c D"]),
    d!(Leader, "needs_you", "Needs you", ["Space i"], ["C-c i"]),
    d!(Leader, "workflows", "Workflows", ["Space w"], ["C-c w"]),
    d!(Leader, "settings", "Settings", ["Space ,"], ["C-c ,"]),
    d!(Leader, "prs", "Pull requests", ["Space P"], ["C-c P"]),
    d!(Leader, "issues", "Issues", ["Space I"], ["C-c I"]),
    d!(Leader, "usage", "Usage", ["Space u"], ["C-c u"]),
    d!(Leader, "files", "Files", ["Space f"], ["C-c f"]),
    d!(Leader, "takeover", "Takeover (native TUI)", ["Space t"], ["C-c t"]),
    d!(Leader, "subagents", "Subagents", ["Space s"], ["C-c s"]),
    d!(Leader, "activity", "Activity: all / hide ok / Zen", ["Space a"], ["C-c a"]),
    d!(Leader, "implement", "Implement the plan", ["Space y"], ["C-c y"]),
    d!(Leader, "resume_now", "Resume now (usage limit)", ["Space r"], ["C-c r"]),
    d!(Leader, "resume_reset", "Resume at reset", ["Space R"], ["C-c R"]),
    // lists: sidebar and pages
    d!(List, "down", "Down", ["j", "Down"], ["C-n", "Down"]),
    d!(List, "up", "Up", ["k", "Up"], ["C-p", "Up"]),
    d!(List, "top", "Top", ["g g", "Home"], ["A-<", "Home"]),
    d!(List, "bottom", "Bottom", ["G", "End"], ["A->", "End"]),
    d!(List, "half_down", "Half page down", ["C-d"], ["C-v"]),
    d!(List, "half_up", "Half page up", ["C-u"], ["A-v"]),
    d!(List, "open", "Open", ["Enter", "l"], ["Enter"]),
    d!(List, "search", "Search / filter", ["/"], ["C-s"]),
    d!(Sidebar, "back", "Back to the composer", ["Esc", "h", "q"], ["C-g", "Esc"]),
    d!(Sidebar, "fold", "Fold / open this group", ["z"], ["C-c z"]),
    d!(Sidebar, "pin", "Pin / unpin", ["p"], ["C-c p"]),
    d!(Sidebar, "archive", "Archive / unarchive", ["x"], ["C-c x"]),
    d!(Sidebar, "close_thread", "Close: archive or delete…", ["D"], ["C-c D"]),
    // timeline
    d!(Timeline, "scroll_down", "Scroll down", ["j", "Down"], ["C-n", "Down"]),
    d!(Timeline, "scroll_up", "Scroll up", ["k", "Up"], ["C-p", "Up"]),
    d!(Timeline, "half_down", "Half page down", ["C-d"], ["C-v"]),
    d!(Timeline, "half_up", "Half page up", ["C-u"], ["A-v"]),
    d!(Timeline, "top", "Oldest", ["g g"], ["A-<"]),
    d!(Timeline, "bottom", "Newest", ["G"], ["A->"]),
    d!(Timeline, "write", "Write a message", ["i", "a"], ["C-g", "Esc"]),
    d!(Timeline, "expand", "Expand / fold tool calls", ["o", "Enter"], ["Enter"]),
    d!(Timeline, "answer", "Answer option 1-3", ["1", "2", "3"], ["1", "2", "3"]),
    d!(Timeline, "allow", "Approval: allow once", ["y"], ["C-c C-c"]),
    d!(Timeline, "allow_thread", "Approval: allow for thread", ["Y"], ["C-c C-a"]),
    d!(Timeline, "deny", "Approval: deny", ["n"], ["C-c C-k"]),
    d!(Timeline, "open_pr", "Open PR in browser", ["g p"], ["C-c p"]),
    d!(Timeline, "queue", "Edit queued messages", ["Q"], []),
    // composer, typing (vim INSERT, emacs always)
    d!(Compose, "send", "Send / steer", ["Enter"], ["Enter"]),
    d!(Compose, "queue_msg", "Popover: next · suggestion: accept · list item: indent", ["Tab"], ["Tab"]),
    d!(Compose, "edit_queue", "Popover: previous · line up · sent messages", ["Up"], ["Up"]),
    d!(Compose, "newline", "New line (continues a list)", ["C-j", "S-Enter"], ["C-j", "S-Enter"]),
    d!(Compose, "paste_image", "Paste an image", ["C-v"], []),
    d!(Compose, "normal", "Close the popover · dismiss the suggestion · NORMAL mode", ["Esc", "C-["], []),
    d!(Compose, "left", "Cursor left", ["Left"], ["C-b", "Left"]),
    d!(Compose, "right", "Cursor right", ["Right"], ["C-f", "Right"]),
    d!(Compose, "word_back", "Word back", ["C-Left"], ["A-b"]),
    d!(Compose, "word_fwd", "Word forward", ["C-Right"], ["A-f"]),
    d!(Compose, "line_start", "Line start", ["Home"], ["C-a", "Home"]),
    d!(Compose, "line_end", "Line end", ["End"], ["C-e", "End"]),
    d!(Compose, "del_word", "Delete word back", ["C-w"], ["A-BS"]),
    d!(Compose, "del_start", "Delete to line start", ["C-u"], []),
    d!(Compose, "kill_end", "Delete to line end", [], ["C-k"]),
    d!(Compose, "del_char", "Delete char", ["Delete"], ["C-d", "Delete"]),
    // composer, vim NORMAL
    d!(ComposeNormal, "insert", "Insert before cursor", ["i"], []),
    d!(ComposeNormal, "append", "Append after cursor", ["a"], []),
    d!(ComposeNormal, "insert_start", "Insert at line start", ["I"], []),
    d!(ComposeNormal, "append_end", "Append at line end", ["A"], []),
    d!(ComposeNormal, "left", "Left", ["h", "Left"], []),
    d!(ComposeNormal, "right", "Right", ["l", "Right"], []),
    d!(ComposeNormal, "word_fwd", "Next word", ["w"], []),
    d!(ComposeNormal, "word_back", "Previous word", ["b"], []),
    d!(ComposeNormal, "word_end", "End of word", ["e"], []),
    d!(ComposeNormal, "line_start", "Line start", ["0", "^"], []),
    d!(ComposeNormal, "line_end", "Line end", ["$"], []),
    d!(ComposeNormal, "del_char", "Delete char", ["x"], []),
    d!(ComposeNormal, "del_word", "Delete word", ["d w"], []),
    d!(ComposeNormal, "change_word", "Change word", ["c w"], []),
    d!(ComposeNormal, "del_end", "Delete to end", ["D"], []),
    d!(ComposeNormal, "change_end", "Change to end", ["C"], []),
    d!(ComposeNormal, "del_line", "Delete line", ["d d"], []),
    d!(ComposeNormal, "change_line", "Change line", ["c c", "S"], []),
    d!(ComposeNormal, "history_prev", "Previous sent message", ["k", "Up"], []),
    d!(ComposeNormal, "history_next", "Next sent message", ["j", "Down"], []),
    d!(ComposeNormal, "send", "Send / steer", ["Enter"], []),
    d!(ComposeNormal, "to_timeline", "Leave the composer (conversation)", ["Esc"], []),
    // queue
    d!(Queue, "up", "Previous", ["k", "Up"], ["C-p", "Up"]),
    d!(Queue, "down", "Next", ["j", "Down"], ["C-n", "Down"]),
    d!(Queue, "move_up", "Move up", ["K", "S-Up"], ["A-p", "S-Up"]),
    d!(Queue, "move_down", "Move down", ["J", "S-Down"], ["A-n", "S-Down"]),
    d!(Queue, "edit", "Edit", ["e", "Enter"], ["Enter"]),
    d!(Queue, "cancel", "Cancel message", ["d d", "x"], ["C-d"]),
    d!(Queue, "leave", "Leave queue", ["Esc"], ["Esc", "C-g"]),
    // picker
    d!(Picker, "down", "Next", ["Down", "C-n", "C-j"], ["Down", "C-n"]),
    d!(Picker, "up", "Previous", ["Up", "C-p", "C-k"], ["Up", "C-p"]),
    d!(Picker, "accept", "Choose", ["Enter"], ["Enter"]),
    d!(Picker, "cancel", "Cancel", ["Esc"], ["Esc", "C-g"]),
    // thread options popup
    d!(Options, "down", "Next row", ["j", "Down", "Tab"], ["C-n", "Down", "Tab"]),
    d!(Options, "up", "Previous row", ["k", "Up", "S-Tab"], ["C-p", "Up", "S-Tab"]),
    d!(Options, "next", "Next value", ["l", "Right", "Space"], ["C-f", "Right", "Space"]),
    d!(Options, "prev", "Previous value", ["h", "Left"], ["C-b", "Left"]),
    d!(Options, "close", "Done", ["Esc", "q", "Enter"], ["C-g", "Esc", "Enter"]),
    // needs you
    d!(Inbox, "allow_once", "Approval: allow once", ["y"], ["y"]),
    d!(Inbox, "allow_thread", "Approval: allow for thread", ["a"], ["a"]),
    d!(Inbox, "deny", "Approval / ask: deny", ["n"], ["n"]),
    d!(Inbox, "answer", "Question: pick option 1-3", ["1", "2", "3"], ["1", "2", "3"]),
    d!(Inbox, "back", "Back", ["Esc", "q"], ["C-g", "Esc"]),
    // settings
    d!(Settings, "next_tab", "Next tab", ["Tab", "L", "Right"], ["Tab", "Right"]),
    d!(Settings, "prev_tab", "Previous tab", ["S-Tab", "H", "Left"], ["S-Tab", "Left"]),
    d!(Settings, "override", "Add Project override", ["o"], ["o"]),
    d!(Settings, "clear", "Clear Project override", ["x"], ["C-d"]),
    d!(Settings, "toggle", "Toggle / mark keep-drop", ["Space"], ["Space"]),
    d!(Settings, "back", "Back", ["Esc", "q"], ["C-g", "Esc"]),
    // subagent
    d!(Subagent, "stop", "Stop", ["Space x"], ["C-c x"]),
    d!(Subagent, "background", "Background (Claude)", ["Space g"], ["C-c g"]),
    d!(Subagent, "back", "Back", ["Esc", "q"], ["Esc", "C-g"]),
    // terminal
    d!(Terminal, "back", "Leave the Terminal (keys go to the PTY otherwise)", ["C-\\ C-n"], ["C-\\ C-n"]),
    // diff (placeholder context kept for remaps)
    d!(Diff, "back", "Back", ["Esc"], ["C-g"]),
];

pub type Seq = Vec<KeyEvent>;

pub fn parse_key(tok: &str) -> Option<KeyEvent> {
    let mut mods = KeyModifiers::NONE;
    let mut rest = tok;
    loop {
        if rest.len() > 2 && (rest.starts_with("C-") || rest.starts_with("A-") || rest.starts_with("S-")) {
            mods |= match &rest[..1] {
                "C" => KeyModifiers::CONTROL,
                "A" => KeyModifiers::ALT,
                _ => KeyModifiers::SHIFT,
            };
            rest = &rest[2..];
        } else {
            break;
        }
    }
    let code = match rest {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" if mods.contains(KeyModifiers::SHIFT) => {
            mods.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        "Tab" => KeyCode::Tab,
        "Space" => KeyCode::Char(' '),
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "BS" => KeyCode::Backspace,
        "Delete" => KeyCode::Delete,
        "[" if mods.contains(KeyModifiers::CONTROL) => {
            mods = KeyModifiers::NONE;
            KeyCode::Esc
        }
        f if f.len() > 1 && f.starts_with('F') => KeyCode::F(f[1..].parse().ok()?),
        c if c.chars().count() == 1 => KeyCode::Char(c.chars().next()?),
        _ => return None,
    };
    Some(norm(KeyEvent::new(code, mods)))
}

/// Normalise so lookups match what terminals send: shift is implied by the char itself.
pub fn norm(k: KeyEvent) -> KeyEvent {
    let mut m = k.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
    let code = match k.code {
        KeyCode::Char(c) => {
            m.remove(KeyModifiers::SHIFT);
            KeyCode::Char(if m.contains(KeyModifiers::CONTROL) { c.to_ascii_lowercase() } else { c })
        }
        KeyCode::BackTab => {
            m.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        c => c,
    };
    KeyEvent::new(code, m)
}

pub fn show_key(k: &KeyEvent) -> String {
    let mut s = String::new();
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        s.push_str("C-");
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        s.push_str("A-");
    }
    if k.modifiers.contains(KeyModifiers::SHIFT) {
        s.push_str("S-");
    }
    s.push_str(&match k.code {
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::BackTab => "S-Tab".into(),
        KeyCode::F(n) => format!("F{n}"),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Esc".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::PageUp => "PgUp".into(),
        KeyCode::PageDown => "PgDn".into(),
        c => format!("{c:?}"),
    });
    s
}

pub fn show_seq(s: &Seq) -> String {
    s.iter().map(show_key).collect::<Vec<_>>().join(" ")
}

pub struct Keymap {
    pub preset: Preset,
    pub source: String,
    /// (ctx, action) -> sequences
    pub binds: HashMap<(Ctx, &'static str), Vec<Seq>>,
    pub overridden: Vec<String>,
}

impl Keymap {
    pub fn new(preset: Preset, overrides: Option<(String, String)>) -> Self {
        let mut binds = HashMap::new();
        for d in DEFS {
            let keys = match preset {
                Preset::Vim => d.vim,
                Preset::Emacs => d.emacs,
            };
            let seqs: Vec<Seq> = keys.iter().filter_map(|s| s.split(' ').map(parse_key).collect::<Option<Seq>>()).collect();
            binds.insert((d.ctx, d.id), seqs);
        }
        let mut km = Keymap { preset, source: "built-in".into(), binds, overridden: vec![] };
        if let Some((path, text)) = overrides {
            km.apply(&path, &text);
        }
        km
    }

    /// keys.toml: `preset = "vim"` plus `[context] action = "key"` or `["k1", "k2"]`; `[]` unbinds.
    pub fn preset_from(text: &str) -> Option<Preset> {
        let t: toml::Table = text.parse().ok()?;
        match t.get("preset")?.as_str()? {
            "emacs" => Some(Preset::Emacs),
            _ => Some(Preset::Vim),
        }
    }

    fn apply(&mut self, path: &str, text: &str) {
        let Ok(t) = text.parse::<toml::Table>() else {
            self.source = format!("{path} (parse error, ignored)");
            return;
        };
        self.source = path.into();
        for ctx in Ctx::all() {
            let Some(tbl) = t.get(ctx.name()).and_then(|v| v.as_table()) else { continue };
            for (action, v) in tbl {
                let Some(def) = DEFS.iter().find(|d| d.ctx == ctx && d.id == action) else {
                    self.overridden.push(format!("unknown action {}.{action}", ctx.name()));
                    continue;
                };
                let strs: Vec<&str> = match v {
                    toml::Value::String(s) => vec![s.as_str()],
                    toml::Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect(),
                    _ => continue,
                };
                let seqs: Vec<Seq> = strs.iter().filter_map(|s| s.split(' ').map(parse_key).collect::<Option<Seq>>()).collect();
                self.overridden.push(format!("{}.{action}", ctx.name()));
                self.binds.insert((ctx, def.id), seqs);
            }
        }
    }

    /// Resolve a key sequence against a context chain. Returns the action, or whether the
    /// sequence is a prefix of some binding (so we should wait for more keys).
    pub fn lookup(&self, chain: &[Ctx], seq: &Seq) -> Lookup {
        let mut prefix = false;
        for ctx in chain {
            for d in DEFS.iter().filter(|d| d.ctx == *ctx) {
                for s in self.binds.get(&(d.ctx, d.id)).into_iter().flatten() {
                    if s == seq {
                        return Lookup::Action(*ctx, d.id);
                    }
                    if s.len() > seq.len() && s[..seq.len()] == seq[..] {
                        prefix = true;
                    }
                }
            }
        }
        if prefix { Lookup::Prefix } else { Lookup::None }
    }

    pub fn keys_for(&self, ctx: Ctx, id: &str) -> String {
        let v: Vec<String> = DEFS.iter().filter(|d| d.ctx == ctx && d.id == id).flat_map(|d| self.binds.get(&(d.ctx, d.id)).into_iter().flatten().map(show_seq)).collect();
        v.join(" / ")
    }
}

pub enum Lookup {
    Action(Ctx, &'static str),
    Prefix,
    None,
}
