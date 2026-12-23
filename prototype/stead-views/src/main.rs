//! PROTOTYPE — throwaway. Answers "how should stead look and move?" (soodoh/stead#37) and
//! "how does stead draw its own terminal tabs and splits?" (soodoh/stead#53).
//!
//! Round 3: the T3-style layout only, with explicit focus regions (sidebar / conversation /
//! composer), a vim-modal composer, mouse, a thread-options popup, Shift-Tab mode cycling,
//! configurable harness icons and a declarative statusline. Fake data; nothing talks to a steady.

mod comp;
mod compkeys;
mod compui;
mod config;
mod conv;
mod convcopy;
mod costs;
mod data;
mod keymap;
mod md;
mod newthread;
mod pages;
mod procicons;
mod sim;
mod tabs;
mod term;
mod termapp;
mod ui;

use config::UiConfig;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use data::*;
use keymap::{Ctx, Keymap, Lookup, Preset, Seq};
use ratatui::layout::Rect;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Clone, PartialEq, Debug)]
pub enum Obj {
    /// The new-thread page: a blank composer.
    Draft,
    Thread(usize),
    Subagent(usize, usize),
    Terminal(usize),
    Inbox,
    Settings,
    Workflows,
    Prs,
    Issues,
    Usage,
    /// A program stead launches but does not draw: $EDITOR, $PAGER, a Takeover TUI.
    External(String, String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus {
    Sidebar,
    Timeline,
    Composer,
    /// A page (Needs you, Settings, Workflows): its own list has focus.
    Page,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mux {
    None,
    Herdr,
    Tmux,
}

/// `client.toml` `terminal.panel` (F2 in the prototype): where the Conversation tab's terminal
/// pane opens. Narrow and phone widths always use `Full`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PanelMode {
    Bottom,
    Right,
    /// The pane takes the whole tab, like a zoom; the toggle flips between it and the Conversation.
    Full,
}

#[derive(Clone)]
pub enum PickerKind {
    Projects,
    Palette,
    Model,
    Files,
    Slash { skills_only: bool },
}

#[derive(Clone)]
pub struct Picker {
    pub kind: PickerKind,
    pub query: String,
    pub sel: usize,
}

#[derive(Clone)]
pub enum PAct {
    Project(usize),
    Open(Obj),
    Model(usize),
    Slash(&'static str),
    Act(&'static str),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hit {
    SideRow(usize),
    Composer,
    Timeline,
    Chip(usize),
    Toggle(&'static str),
    OptRow(usize),
    PickRow(usize),
    /// A popover row, a pending message, and a prototype switch (its F-key).
    Pop(usize),
    Pend(usize),
    Proto(u8),
    /// The running-work line above the composer (usize::MAX) or a row of its list.
    Running(usize),
    Newest,
    ConvMenu(usize),
    Send,
    Pane(usize, tabs::Leaf),
    Tab(usize),
    NewTab,
    PageRow(usize),
    PageTab(usize),
    NewRow(usize),
    /// A URL drawn on screen (index into App::links); real stead also writes it as an OSC 8 link.
    Link(usize),
}

/// Per-thread choices shown under the composer and in the options popup. Id 0 is the draft.
#[derive(Clone)]
pub struct Opts {
    pub profile: usize,
    pub model: usize,
    pub effort: usize,
    pub mode: usize,
    pub env: usize,
    pub workspace: usize,
    pub base: usize,
    pub project: usize,
}

pub const PROFILES: [(&str, Harness); 4] = [("claude-opus", Harness::Claude), ("claude-sonnet", Harness::Claude), ("pi-sonnet", Harness::Pi), ("agy-default", Harness::Agy)];
/// Where a new thread starts. Optional: the default is the project's main checkout, and the
/// agent may branch or make worktrees itself as it works.
pub const CHECKOUTS: [&str; 4] = ["main checkout · current branch (main)", "new worktree · agent names it", "new worktree · fix/worktree-race", "existing worktree · wt/spool"];
/// (name, environment, path)
pub const PROJECTS: [(&str, &str, &str); 5] = [("stead", "devbox", "/home/dev/Projects/stead"), ("dotfiles", "devbox", "/home/dev/.local/share/dotfiles-repo"), ("homelab", "docker-host", "/srv/homelab"), ("openbudget", "devbox", "/home/dev/Projects/openbudget"), ("websites", "devbox", "/home/dev/Projects/websites")];
/// `App::project` for the All Projects view.
pub const ALL: usize = usize::MAX;

#[derive(Clone)]
pub struct View {
    pub obj: Obj,
    pub back: Vec<Obj>,
    pub focus: Focus,
    /// vim: composer in NORMAL mode
    pub normal: bool,
    pub text: String,
    pub cur: usize,
    pub hist: Option<usize>,
    pub sel: usize,
    pub side_sel: usize,
    pub scroll: u16,
    pub tab: usize,
    pub picker: Option<Picker>,
    pub options: Option<usize>,
    pub qsel: Option<usize>,
    pub help: bool,
    pub help_scroll: u16,
    pub expanded: bool,
}

impl View {
    pub fn new(obj: Obj) -> Self {
        View { obj, back: vec![], focus: Focus::Composer, normal: false, text: String::new(), cur: 0, hist: None, sel: 0, side_sel: 0, scroll: 0, tab: 0, picker: None, options: None, qsel: None, help: false, help_scroll: 0, expanded: false }
    }
}

#[derive(Clone)]
pub enum Target {
    Obj(Obj),
    Toast(String),
    Palette,
    NewThread,
    Group(&'static str),
    Projects,
    None,
}

#[derive(Clone)]
pub struct Entry {
    pub section: &'static str,
    pub kind: &'static str,
    pub title: String,
    pub meta: String,
    pub target: Target,
}

pub struct App {
    pub mux: Mux,
    pub panes: Vec<View>,
    pub focus: usize,
    pub threads: Vec<ThreadMeta>,
    pub inbox: Vec<NeedsYou>,
    pub queues: HashMap<usize, Vec<String>>,
    pub answered: HashSet<usize>,
    pub limit_armed: bool,
    pub activity: u8,
    pub show_workflow: bool,
    pub overrides: HashSet<&'static str>,
    pub device_keep: HashMap<usize, bool>,
    pub toast: Option<String>,
    pub quit: bool,
    pub next_id: usize,
    pub keys: Keymap,
    pub keys_file: Option<(String, String)>,
    pub pending: Seq,
    pub phone: bool,
    pub narrow_hint: bool,
    pub sidebar_shown: bool,
    pub diff: bool,
    pub drawer: bool,
    pub details: bool,
    pub opts: HashMap<usize, Opts>,
    pub ui: UiConfig,
    pub ui_idx: usize,
    pub ui_custom: Option<UiConfig>,
    pub hits: RefCell<Vec<(Rect, Hit)>>,
    pub project: usize,
    /// Sidebar groups the user collapsed; sticky across restarts.
    pub collapsed: HashSet<String>,
    pub state_path: Option<String>,
    pub last_thread: Option<usize>,
    /// Unsent composer text per thread, kept when you switch away.
    pub drafts: HashMap<String, String>,
    pub panel: PanelMode,
    /// `client.toml` `terminal.edge` (F9): "tab" (true) or "wrap".
    pub edge_tab: bool,
    pub last_click: Option<(std::time::Instant, usize, u16, u16, u8)>,
    /// Each Thread's tabs and splits (part of its Open items).
    pub layouts: HashMap<usize, tabs::ThreadLayout>,
    pub terms: RefCell<HashMap<usize, term::Term>>,
    /// Splits drawn in the last frame: (tab, leaf, rect), for focus moves and the mouse.
    pub pane_rects: RefCell<Vec<(usize, tabs::Leaf, Rect)>>,
    pub next_term: usize,
    pub drag: Option<(usize, (u16, u16), Rect)>,
    pub restored: usize,
    /// The pages prototype (#52).
    pub pg: pages::PState,
    /// The Usage page's Cost & tokens tab.
    pub cs: costs::CState,
    /// ui.toml `[tabs] format` preset (F4) and `conversation_icon` (F10).
    pub tab_fmt: usize,
    pub conv_icon: usize,
    /// C-c / C-d pressed once: quit on the second press within two seconds.
    pub quit_arm: Option<(std::time::Instant, &'static str)>,
    /// Threads whose turn was stopped in this prototype session.
    pub stopped: HashSet<usize>,
    /// The New thread picker.
    pub nt: Option<newthread::Nt>,
    /// Empty Threads (no message yet) and their Project: listed above Pinned as drafts.
    pub fresh: HashMap<usize, &'static str>,
    /// Messages sent in Threads made in this prototype session.
    pub sent: HashMap<usize, Vec<&'static str>>,
    pub links: RefCell<Vec<String>>,
    /// The last view used in each project (ALL included).
    pub last_view: HashMap<usize, Obj>,
    /// Conversation copy mode, the conversation as last drawn, and a mouse selection in it.
    pub cc: RefCell<Option<convcopy::Cc>>,
    pub conv: RefCell<convcopy::Cache>,
    pub cdrag: std::cell::Cell<Option<((usize, usize), (usize, usize))>>,
    /// client.toml sidebar.show_new_thread / sidebar.show_palette.
    pub side_new: bool,
    pub side_palette: bool,
    /// The open popup's rect, for click-outside-to-close.
    pub modal: RefCell<Option<Rect>>,
    /// The composer prototype (#444).
    pub pvars: comp::Variants,
    pub comps: HashMap<usize, comp::Comp>,
    /// The conversation prototype (#445).
    pub tl: conv::Tl,
}

impl App {
    fn new(preset: Option<Preset>, keys_file: Option<(String, String)>, ui_custom: Option<UiConfig>) -> Self {
        let mut queues = HashMap::new();
        queues.insert(1, vec!["after clippy, run the full nextest suite".to_string(), "then update the PR description".to_string()]);
        let preset = preset.or_else(|| keys_file.as_ref().and_then(|(_, t)| Keymap::preset_from(t))).unwrap_or(Preset::Vim);
        let threads = threads();
        let mut opts = HashMap::new();
        for t in &threads {
            let p = PROFILES.iter().position(|(n, _)| *n == t.profile).unwrap_or(0);
            let mode = if t.id == 1 { 1 } else { 0 };
            opts.insert(t.id, Opts { profile: p, model: if t.profile == "claude-sonnet" { 1 } else { 0 }, effort: if t.harness == Harness::Claude { 2 } else { 3.min(efforts(t.harness).len() - 1) }, mode, env: if t.env == "devbox" { 0 } else { 1 }, workspace: if t.branch.starts_with("wt/") { 1 } else { 0 }, base: 0, project: 0 });
        }
        opts.insert(0, Opts { profile: 0, model: 0, effort: 2, mode: 0, env: 0, workspace: 1, base: 0, project: 0 });
        let ui = ui_custom.clone().unwrap_or_else(|| config::presets().remove(0));
        let mut first = View::new(Obj::Thread(1));
        first.side_sel = 4;
        App {
            mux: Mux::None,
            panes: vec![first],
            focus: 0,
            threads,
            inbox: needs_you(),
            queues,
            answered: HashSet::new(),
            limit_armed: true,
            activity: 0,
            show_workflow: false,
            overrides: ["worktrees.setup_command"].into_iter().collect(),
            device_keep: HashMap::new(),
            toast: Some("C-Space t terminal pane · A-t terminal tab · A-v/A-s split · A-h/j/k/l move · C-Space [ copy · C-Space f quick select · F2 pane position · F9 edge".into()),
            quit: false,
            next_id: 100,
            keys: Keymap::new(preset, keys_file.clone()),
            keys_file,
            pending: vec![],
            phone: false,
            narrow_hint: false,
            sidebar_shown: true,
            diff: false,
            drawer: false,
            details: false,
            opts,
            ui,
            ui_idx: 0,
            ui_custom,
            hits: RefCell::new(vec![]),
            project: 0,
            collapsed: ["Archived".to_string()].into_iter().collect(),
            state_path: None,
            last_thread: None,
            drafts: HashMap::new(),
            panel: PanelMode::Bottom,
            edge_tab: true,
            last_click: None,
            layouts: HashMap::new(),
            terms: RefCell::new(HashMap::new()),
            pane_rects: RefCell::new(vec![]),
            next_term: 0,
            drag: None,
            restored: 0,
            pg: pages::PState::new(),
            cs: costs::CState::new(),
            tab_fmt: 0,
            conv_icon: 0,
            quit_arm: None,
            stopped: HashSet::new(),
            nt: None,
            fresh: HashMap::new(),
            sent: HashMap::new(),
            links: RefCell::new(vec![]),
            last_view: HashMap::new(),
            cc: RefCell::new(None),
            conv: RefCell::new(Default::default()),
            cdrag: std::cell::Cell::new(None),
            side_new: true,
            side_palette: true,
            modal: RefCell::new(None),
            pvars: Default::default(),
            comps: HashMap::new(),
            tl: Default::default(),
        }
    }

    pub fn thread(&self, id: usize) -> &ThreadMeta {
        self.threads.iter().find(|t| t.id == id).unwrap_or(&self.threads[0])
    }
    fn thread_mut(&mut self, id: usize) -> Option<&mut ThreadMeta> {
        self.threads.iter_mut().find(|t| t.id == id)
    }
    pub fn v(&self) -> &View {
        &self.panes[self.focus]
    }
    fn vm(&mut self) -> &mut View {
        &mut self.panes[self.focus]
    }
    pub fn vim(&self) -> bool {
        self.keys.preset == Preset::Vim
    }
    /// Thread id the focused View's composer belongs to; 0 for the draft.
    pub fn oid(&self) -> Option<usize> {
        match self.v().obj {
            Obj::Thread(id) => Some(id),
            Obj::Draft => Some(0),
            _ => None,
        }
    }
    fn tid(&self) -> Option<usize> {
        if let Obj::Thread(id) = self.v().obj { Some(id) } else { None }
    }
    pub fn opts_for(&self, id: usize) -> &Opts {
        &self.opts[&id]
    }
    pub fn harness_of(&self, id: usize) -> Harness {
        PROFILES[self.opts[&id].profile].1
    }
    pub fn model_of(&self, id: usize) -> &'static str {
        let h = self.harness_of(id);
        models(h)[self.opts[&id].model.min(models(h).len() - 1)]
    }
    pub fn effort_of(&self, id: usize) -> &'static str {
        let h = self.harness_of(id);
        efforts(h)[self.opts[&id].effort.min(efforts(h).len() - 1)]
    }

    pub fn obj_title(&self, o: &Obj) -> String {
        match o {
            Obj::Draft => "New thread".into(),
            Obj::Thread(id) => self.thread(*id).title.into(),
            Obj::Subagent(_, sid) => subagents().into_iter().find(|s| s.sid == *sid).map(|s| s.name).unwrap_or("subagent").into(),
            Obj::Terminal(id) => terminals().into_iter().find(|t| t.id == *id).map(|t| t.title).unwrap_or("terminal").into(),
            Obj::Inbox => "Needs you".into(),
            Obj::Settings => "Settings".into(),
            Obj::Workflows => "Workflows".into(),
            Obj::Prs => "Pull requests".into(),
            Obj::Issues => "Issues".into(),
            Obj::Usage => "Usage".into(),
            Obj::External(t, _) => t.clone(),
        }
    }

    /// The sidebar is the navigator: Threads and pages replace the main column. Only Terminals
    /// and external programs (editor, pager, Takeover) get their own multiplexer pane.
    pub fn open(&mut self, obj: Obj) {
        if !matches!(obj, Obj::External(..) | Obj::Terminal(_) | Obj::Draft) {
            self.last_view.insert(self.project, obj.clone());
        }
        match &obj {
            Obj::Terminal(_) if self.mux == Mux::None => {
                self.drawer = true;
                self.toast = Some("Terminal opened in the bottom drawer".into());
                return;
            }
            Obj::Terminal(_) | Obj::External(..) if self.mux != Mux::None => {
                let cmd = match self.mux {
                    Mux::Herdr => "herdr layout.apply split-right",
                    _ => "tmux split-window -h",
                };
                self.toast = Some(format!("{cmd} ▸ {}", self.obj_title(&obj)));
                if self.panes.len() >= 2 {
                    self.panes.pop();
                }
                let mut v = View::new(obj);
                v.focus = Focus::Page;
                self.panes.push(v);
                self.focus = self.panes.len() - 1;
                return;
            }
            _ => {}
        }
        if let (Obj::Thread(cur), true) = (&self.v().obj, obj != self.v().obj) {
            self.last_thread = Some(*cur);
        }
        let key = |o: &Obj| format!("{o:?}");
        let (old_key, old_text) = (key(&self.v().obj), self.v().text.clone());
        if !old_text.is_empty() {
            self.drafts.insert(old_key, old_text);
        } else {
            self.drafts.remove(&old_key);
        }
        let restored = self.drafts.get(&key(&obj)).cloned().unwrap_or_default();
        let page = matches!(obj, Obj::Inbox | Obj::Terminal(_) | Obj::External(..)) || pages::is_page(&obj);
        if pages::is_page(&obj) {
            self.pg.drill = false;
            self.pg.expanded = None;
            self.pg.group_sel = None;
        }
        let v = self.vm();
        if v.obj != obj {
            let old = std::mem::replace(&mut v.obj, obj);
            v.back.push(old);
        }
        v.scroll = 0;
        v.sel = 0;
        v.tab = 0;
        v.qsel = None;
        v.cur = restored.chars().count();
        v.text = restored;
        v.normal = false;
        v.expanded = false;
        // Opening a Thread lands in the composer, ready to type (as in T3).
        v.focus = if page { Focus::Page } else { Focus::Composer };
    }

    fn back(&mut self) {
        let v = self.vm();
        if let Some(o) = v.back.pop() {
            v.obj = o;
            v.focus = if matches!(v.obj, Obj::Thread(_) | Obj::Draft) { Focus::Composer } else { Focus::Page };
            v.sel = 0;
        }
    }

    // ---------- sidebar ----------

    pub fn sidebar_entries(&self) -> Vec<Entry> {
        let mut e = vec![
            Entry { section: "top", kind: "nav", title: "New thread".into(), meta: self.first_key(Ctx::Global, "new_thread"), target: Target::NewThread },
            Entry { section: "top", kind: "nav", title: "Command Palette".into(), meta: self.first_key(Ctx::View, "palette"), target: Target::Palette },
            Entry { section: "top", kind: "needs", title: "Needs you".into(), meta: self.inbox.len().to_string(), target: Target::Obj(Obj::Inbox) },
        ];
        // client.toml sidebar.show_new_thread / show_palette: experienced users use the keys
        e.retain(|x| (x.title != "New thread" || self.side_new) && (x.title != "Command Palette" || self.side_palette));
        // 1. empty Threads (drafts), 2. active Threads with pinned ones first, 3. the Archived
        // group (folded by default). Only Archived is a group; the rest are plain lists.
        let mut fresh: Vec<usize> = self.fresh.keys().copied().filter(|id| self.in_view(*id)).collect();
        fresh.sort_by(|a, b| b.cmp(a));
        for id in fresh {
            e.push(Entry { section: "New", kind: "thread", title: self.thread(id).title.into(), meta: "now".into(), target: Target::Obj(Obj::Thread(id)) });
        }
        let visible = |t: &&ThreadMeta| (!t.workflow || self.show_workflow) && !self.fresh.contains_key(&t.id) && self.in_view(t.id);
        let active: Vec<&ThreadMeta> = {
            let mut v: Vec<&ThreadMeta> = self.threads.iter().filter(visible).filter(|t| matches!(t.section, Section::Pinned | Section::Active)).collect();
            v.sort_by_key(|t| (t.section != Section::Pinned, t.status != Status::Working));
            v
        };
        for t in &active {
            e.push(Entry { section: "Active", kind: "thread", title: t.title.into(), meta: t.age.into(), target: Target::Obj(Obj::Thread(t.id)) });
        }
        let archived: Vec<&ThreadMeta> = self.threads.iter().filter(visible).filter(|t| t.section == Section::Archived).collect();
        if !archived.is_empty() {
            e.push(Entry { section: "Archived", kind: "group", title: "Archived".into(), meta: archived.len().to_string(), target: Target::Group("Archived") });
            let folded = self.collapsed.contains("Archived");
            for t in archived.iter().filter(|t| !folded || self.has_draft(t.id)) {
                // a folded Archived group still shows the threads you've drafted in, below it
                e.push(Entry { section: if folded { "ArchivedDraft" } else { "Archived" }, kind: "thread", title: t.title.into(), meta: t.age.into(), target: Target::Obj(Obj::Thread(t.id)) });
            }
        }
        if !e.iter().any(|x| x.kind == "thread" || x.kind == "group") {
            let what = if self.project == ALL { "No threads yet".to_string() } else { format!("No threads in {} yet", PROJECTS[self.project].0) };
            e.push(Entry { section: "empty", kind: "empty", title: what, meta: String::new(), target: Target::NewThread });
        }
        for (t, target) in [("Workflows", Target::Obj(Obj::Workflows)), ("Pull requests", Target::Obj(Obj::Prs)), ("Issues", Target::Obj(Obj::Issues)), ("Usage", Target::Obj(Obj::Usage)), ("Settings", Target::Obj(Obj::Settings))] {
            e.push(Entry { section: "bottom", kind: "nav", title: t.into(), meta: String::new(), target });
        }
        e
    }

    // ---------- client state: PROTOTYPE file, wipe me ----------

    pub fn load_state(&mut self) {
        let Some(p) = &self.state_path else { return };
        let Ok(text) = std::fs::read_to_string(p) else { return };
        let Ok(t) = text.parse::<toml::Table>() else { return };
        if let Some(c) = t.get("collapsed").and_then(|v| v.as_array()) {
            self.collapsed = c.iter().filter_map(|x| x.as_str()).map(String::from).collect();
        }
        if let Some(pr) = t.get("project").and_then(|v| v.as_integer()) {
            self.project = if pr < 0 || pr as usize >= PROJECTS.len() { ALL } else { pr as usize };
        }
        self.panel = match t.get("terminal_panel").and_then(|v| v.as_str()) {
            Some("right") => PanelMode::Right,
            Some("full") => PanelMode::Full,
            _ => PanelMode::Bottom,
        };
        self.side_new = t.get("sidebar_show_new_thread").and_then(|v| v.as_bool()).unwrap_or(true);
        self.side_palette = t.get("sidebar_show_palette").and_then(|v| v.as_bool()).unwrap_or(true);
        self.pg.used = t.get("usage_show").and_then(|v| v.as_str()) == Some("used");
        self.edge_tab = t.get("terminal_edge").and_then(|v| v.as_str()) != Some("wrap");
        if let Some(l) = t.get("layouts").and_then(|v| v.as_array()) {
            let saved: Vec<String> = l.iter().filter_map(|x| x.as_str()).map(String::from).collect();
            let n = self.decode_layouts(&saved);
            if n > 0 {
                self.restored = n;
            }
        }
    }

    pub fn save_state(&self) {
        let Some(p) = &self.state_path else { return };
        let mut c: Vec<&String> = self.collapsed.iter().collect();
        c.sort();
        let v = match self.panel {
            PanelMode::Bottom => "bottom",
            PanelMode::Right => "right",
            PanelMode::Full => "full",
        };
        let body = format!("# PROTOTYPE client state for stead-views; delete freely\ncollapsed = {:?}\nproject = {}\n# real stead: client.toml [terminal] panel and edge\nterminal_panel = {:?}\nterminal_edge = {:?}\n# real stead: client.toml usage.show\nusage_show = {:?}\nsidebar_show_new_thread = {}\nsidebar_show_palette = {}\n# a Thread's tabs and splits (real stead keeps these in steady, as Open items)\nlayouts = {:?}\n", c, if self.project == ALL { -1 } else { self.project as i64 }, v, if self.edge_tab { "tab" } else { "wrap" }, if self.pg.used { "used" } else { "left" }, self.side_new, self.side_palette, self.encode_layouts());
        if let Some(dir) = std::path::Path::new(p).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, body);
    }

    /// Projects for the picker: active first, then inactive, each alphabetical (case-insensitive);
    /// with a query, ranked by how well they match.
    pub fn project_order(&self, q: &str) -> Vec<usize> {
        let mut v: Vec<(usize, usize)> = (0..PROJECTS.len()).filter_map(|i| newthread::score(PROJECTS[i].0, q).map(|s| (i, s))).collect();
        if q.is_empty() {
            v.sort_by_key(|(i, _)| (!self.project_active(PROJECTS[*i].0), PROJECTS[*i].0.to_lowercase()));
        } else {
            v.sort_by_key(|(i, s)| (*s, PROJECTS[*i].0.to_lowercase()));
        }
        v.into_iter().map(|(i, _)| i).collect()
    }

    /// Is this Thread shown in the current project view (All Projects shows every one)?
    pub fn in_view(&self, id: usize) -> bool {
        self.project == ALL || self.thread(id).project == PROJECTS[self.project].0
    }

    pub fn pname(&self) -> &'static str {
        if self.project == ALL { "All Projects" } else { PROJECTS[self.project].0 }
    }

    /// A Project with at least one active (unarchived) Thread, empty drafts included.
    pub fn project_active(&self, name: &str) -> bool {
        self.threads.iter().any(|t| t.project == name && matches!(t.section, Section::Pinned | Section::Active))
    }

    /// Start in the Project containing `cwd`, on its most recent active Thread or a new draft.
    /// Anywhere else: All Projects, on the last active Thread, or Needs you if there is none.
    pub fn start_in(&mut self, cwd: &str) {
        if let Some(i) = PROJECTS.iter().position(|(_, _, path)| cwd == *path || cwd.starts_with(&format!("{path}/"))) {
            self.switch_project(i);
            self.toast = Some(format!("Started in {} (from the current directory)", PROJECTS[i].0));
        } else {
            self.switch_project(ALL);
            self.toast = Some(format!("{cwd} isn't in a project: showing All Projects"));
        }
    }

    /// Switch project: back to the view last used there, else its most recent active Thread,
    /// else (an inactive project) a new draft Thread.
    pub fn switch_project(&mut self, i: usize) {
        self.project = i;
        self.save_state();
        self.vm().side_sel = 0;
        let order = self.thread_order();
        let alive = |o: &Obj| match o {
            Obj::Thread(id) => order.contains(id) && matches!(self.thread(*id).section, Section::Pinned | Section::Active),
            Obj::Draft => false,
            _ => true,
        };
        if let Some(o) = self.last_view.get(&i).cloned().filter(alive) {
            return self.open(o);
        }
        let first_active = order.iter().copied().find(|id| matches!(self.thread(*id).section, Section::Pinned | Section::Active));
        match (first_active, i) {
            (Some(t), _) => self.open(Obj::Thread(t)),
            (None, ALL) => self.open(Obj::Inbox),
            (None, _) => {
                let (n, env, path) = PROJECTS[i];
                self.new_thread_in(n, env, path, None);
            }
        }
    }

    /// New thread: a draft in the current project, or (All Projects) the project picker.
    pub fn new_thread(&mut self) {
        if self.project == ALL {
            newthread::open(self, None);
        } else {
            let (n, env, path) = PROJECTS[self.project];
            self.new_thread_in(n, env, path, None);
        }
    }

    /// Threads in sidebar order (folds ignored): drafts, pinned, working, active, archived.
    pub fn thread_order(&self) -> Vec<usize> {
        let mut v: Vec<&ThreadMeta> = self.threads.iter().filter(|t| t.section != Section::Deleted && (!t.workflow || self.show_workflow) && self.in_view(t.id)).collect();
        let rank = |t: &ThreadMeta| if self.fresh.contains_key(&t.id) { -1 } else { match (t.section, t.status) {
            (Section::Pinned, _) => 0,
            (Section::Active, Status::Working) => 1,
            (Section::Active, _) => 2,
            _ => 3,
        } };
        v.sort_by_key(|t| rank(t));
        v.into_iter().map(|t| t.id).collect()
    }

    pub fn first_key(&self, ctx: Ctx, id: &str) -> String {
        self.keys.keys_for(ctx, id).split(" / ").next().unwrap_or("").to_string()
    }

    pub fn page_len(&self) -> usize {
        let v = self.v();
        match v.obj {
            Obj::Inbox => self.inbox.len(),
            Obj::Settings => match v.tab {
                0 | 1 => env_settings().len(),
                2 => profiles().len(),
                3 => 3,
                _ => device_prefs().len(),
            },
            Obj::Workflows => runs().len(),
            _ => 1,
        }
        .max(1)
    }

    // ---------- options popup ----------

    /// Settable rows. A new thread picks where it starts; a running thread only changes how the
    /// agent runs. Where it is working is status, shown below the rows (see `working_in`).
    pub fn option_rows(&self, id: usize) -> Vec<(&'static str, String)> {
        let o = self.opts_for(id);
        let mut rows = vec![("Harness profile", PROFILES[o.profile].0.to_string()), ("Model", self.model_of(id).to_string()), ("Effort", self.effort_of(id).to_string()), ("Mode", MODES[o.mode].to_string())];
        if id == 0 || self.fresh.contains_key(&id) {
            let (p, e, _) = PROJECTS[o.project];
            rows.push(("Project", if self.fresh.contains_key(&id) { self.thread(id).project.to_string() } else { format!("{p} · {e}") }));
            rows.push(("Environment", envs()[o.env].0.to_string()));
            rows.push(("Branch / worktree", CHECKOUTS[o.base].to_string()));
        }
        rows
    }

    /// What a running thread is working in, as observed by steady after each tool call.
    pub fn working_in(&self, id: usize) -> Vec<String> {
        let t = self.thread(id);
        let mut v = vec![format!("{} · {} · \u{F126} {} ({})", "stead", t.env, t.branch, if t.branch.starts_with("wt/") { "worktree ~/.local/share/stead/worktrees/stead/cleanup-race" } else { "main checkout" })];
        if id == 1 {
            v.push("also touched: dotfiles · devbox · main".into());
        }
        v
    }

    fn option_step(&mut self, row: usize, d: i32) {
        let Some(id) = self.oid() else { return };
        let started = id != 0 && !self.fresh.contains_key(&id);
        let h = self.harness_of(id);
        let o = self.opts.get_mut(&id).unwrap();
        let step = |v: &mut usize, n: usize| *v = ((*v as i32 + d).rem_euclid(n as i32)) as usize;
        match row {
            0 => {
                step(&mut o.profile, PROFILES.len());
                o.model = 0;
                o.effort = 2.min(efforts(PROFILES[o.profile].1).len() - 1);
                let nh = PROFILES[o.profile].1;
                if started {
                    if let Some(t) = self.thread_mut(id) {
                        t.harness = nh;
                    }
                    self.toast = Some(format!("Next turn runs on {}: a Handoff starts a new harness session", PROFILES[self.opts[&id].profile].0));
                }
            }
            1 => step(&mut o.model, models(h).len()),
            2 => step(&mut o.effort, efforts(h).len()),
            3 => step(&mut o.mode, MODES.len()),
            4 => {
                step(&mut o.project, PROJECTS.len());
                o.env = if PROJECTS[o.project].1 == "devbox" { 0 } else { 1 };
            }
            5 => {
                // the Environments this Project is on (grouped by repository)
                step(&mut o.env, 2);
                let e: &'static str = envs()[o.env].0;
                if let Some(t) = self.thread_mut(id) {
                    t.env = e;
                }
            }
            _ => {
                step(&mut o.base, CHECKOUTS.len());
                o.workspace = usize::from(o.base != 0);
                if o.base == 2 {
                    self.toast = Some("In the real thing this row is a text field: type a branch name, or leave it to the agent".into());
                }
            }
        }
    }

    pub fn palette_items(&self, p: &Picker) -> Vec<(String, String, PAct)> {
        let mut items: Vec<(String, String, PAct)> = match &p.kind {
            PickerKind::Projects => {
                // All Projects first; then active projects; then inactive (greyed) ones. Each
                // part is alphabetical; a query ranks by match instead.
                let mark = |i: usize| if i == self.project { "● " } else { "  " };
                let mut v = vec![];
                if p.query.is_empty() || newthread::score("All Projects", &p.query).is_some() {
                    let n = self.threads.iter().filter(|t| matches!(t.section, Section::Pinned | Section::Active)).count();
                    v.push((format!("{}All Projects", mark(ALL)), format!("{n} active threads · every connected Environment"), PAct::Project(ALL)));
                }
                for i in self.project_order(&p.query) {
                    let (n, e, path) = PROJECTS[i];
                    let k = self.threads.iter().filter(|t| t.project == n && matches!(t.section, Section::Pinned | Section::Active)).count();
                    let meta = if k == 0 { format!("no active threads · {e} · {path}") } else { format!("{k} active · {e} · {path}") };
                    v.push((format!("{}{n}", mark(i)), meta, PAct::Project(i)));
                }
                return v;
            }
            PickerKind::Palette => {
                let mut v = vec![
                    ("New thread".to_string(), self.first_key(Ctx::Global, "new_thread"), PAct::Act("new_thread")),
                    ("Switch project".to_string(), self.pname().to_string(), PAct::Act("projects")),
                    ("Thread options".into(), self.first_key(Ctx::View, "options"), PAct::Act("options")),
                    ("Pick model".into(), self.first_key(Ctx::Leader, "model"), PAct::Act("model")),
                    ("Needs you".into(), format!("{} waiting", self.inbox.len()), PAct::Open(Obj::Inbox)),
                    ("Workflows".into(), "2 need you".into(), PAct::Open(Obj::Workflows)),
                    ("Pull requests".into(), "page".into(), PAct::Open(Obj::Prs)),
                    ("Issues".into(), "page".into(), PAct::Open(Obj::Issues)),
                    ("Usage".into(), "page".into(), PAct::Open(Obj::Usage)),
                    ("Settings".into(), self.first_key(Ctx::Leader, "settings"), PAct::Open(Obj::Settings)),
                ];
                for t in self.threads.iter().filter(|t| t.section != Section::Deleted || !p.query.is_empty()) {
                    v.push((format!("{} {}", t.status.glyph().0, t.title), format!("thread · {}", t.env), PAct::Open(Obj::Thread(t.id))));
                }
                for t in terminals() {
                    v.push((format!("▣ {}", t.title), "terminal".into(), PAct::Open(Obj::Terminal(t.id))));
                }
                for s in subagents() {
                    v.push((format!("◇ {}", s.name), "subagent".into(), PAct::Open(Obj::Subagent(1, s.sid))));
                }
                v
            }
            PickerKind::Model => {
                let id = self.oid().unwrap_or(0);
                let h = self.harness_of(id);
                models(h).iter().enumerate().map(|(i, m)| (m.to_string(), format!("as {} reports it", h.tag().0), PAct::Model(i))).collect()
            }
            PickerKind::Files => files().into_iter().map(|f| (f.to_string(), "$EDITOR".into(), PAct::Open(Obj::External(format!("nvim +88 {f}"), "editor".into())))).collect(),
            PickerKind::Slash { skills_only } => {
                let mut v: Vec<(String, String, PAct)> = vec![];
                if !skills_only {
                    for (c, d) in [("/pin", "stead · Pin"), ("/archive", "stead · Archive"), ("/fork", "stead · Fork"), ("/rewind", "stead · Rewind"), ("/fresh", "stead · Fresh session"), ("/takeover", "stead · native TUI"), ("/model", "stead · pick model"), ("/compact", "claude · passed through"), ("/review", "claude · custom command")] {
                        v.push((c.into(), d.into(), PAct::Slash(c)));
                    }
                }
                for (s, d) in [("$grilling", "skill"), ("$tdd", "skill"), ("$research", "skill")] {
                    v.push((s.into(), d.into(), PAct::Slash(s)));
                }
                v
            }
        };
        let q = p.query.trim_start_matches(['/', '$']).to_lowercase();
        if !q.is_empty() {
            items.retain(|(a, b, _)| a.to_lowercase().contains(&q) || b.to_lowercase().contains(&q));
        }
        items
    }

    // ---------- key dispatch ----------

    pub fn chain(&self) -> Vec<Ctx> {
        let v = self.v();
        if v.picker.is_some() {
            return vec![Ctx::Picker, Ctx::Global];
        }
        if v.options.is_some() {
            return vec![Ctx::Options, Ctx::Global];
        }
        let vim = self.vim();
        match (&v.obj, v.focus) {
            (_, Focus::Sidebar) => vec![Ctx::Sidebar, Ctx::List, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Thread(_), Focus::Timeline) if v.qsel.is_some() => vec![Ctx::Queue, Ctx::View, Ctx::Global],
            (Obj::Thread(_), Focus::Timeline) => vec![Ctx::Timeline, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Thread(_) | Obj::Draft | Obj::Subagent(..), _) if vim && v.normal => vec![Ctx::ComposeNormal, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Thread(_) | Obj::Draft | Obj::Subagent(..), _) if vim => vec![Ctx::Compose, Ctx::View, Ctx::Global],
            (Obj::Thread(_) | Obj::Draft | Obj::Subagent(..), _) => vec![Ctx::Compose, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Inbox, _) => vec![Ctx::Inbox, Ctx::List, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Settings, _) => vec![Ctx::Settings, Ctx::List, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Workflows | Obj::Prs | Obj::Issues | Obj::Usage, _) => vec![Ctx::Inbox, Ctx::List, Ctx::Leader, Ctx::View, Ctx::Global],
            (Obj::Terminal(_), _) => vec![Ctx::Terminal, Ctx::Global],
            (Obj::External(..), _) => vec![Ctx::Global],
        }
    }

    pub fn mode_label(&self) -> Option<&'static str> {
        if !self.vim() || !matches!(self.v().obj, Obj::Thread(_) | Obj::Draft | Obj::Subagent(..)) || self.v().focus != Focus::Composer {
            return None;
        }
        Some(if self.v().normal { "NORMAL" } else { "INSERT" })
    }

    /// Where keys go right now, for the focus badge.
    pub fn focus_label(&self) -> &'static str {
        let v = self.v();
        if v.picker.is_some() || v.options.is_some() {
            return "POPUP";
        }
        match v.focus {
            Focus::Sidebar => "THREADS",
            Focus::Timeline => "CONVERSATION",
            Focus::Composer => "COMPOSER",
            Focus::Page => "PAGE",
        }
    }

    pub fn set_section(&mut self, id: usize, s: Section) {
        if let Some(t) = self.thread_mut(id) {
            t.section = s;
        }
    }

    /// Archive: unpins, ends its Terminals (archived Threads keep none) and background work.
    /// The last active Thread of a project going away drops you to All Projects.
    pub fn archive_thread(&mut self, id: usize) {
        self.set_section(id, Section::Archived);
        self.fresh.remove(&id);
        self.end_terminals(id);
        let title = self.thread(id).title;
        let project = self.thread(id).project;
        if self.project != ALL && !self.project_active(project) {
            self.switch_project(ALL);
            self.toast = Some(format!("Archived “{title}”. {project} has no active threads left: showing All Projects"));
        } else {
            if self.v().obj == Obj::Thread(id) {
                let next = self.thread_order().into_iter().find(|t| matches!(self.thread(*t).section, Section::Pinned | Section::Active));
                self.open(next.map(Obj::Thread).unwrap_or(Obj::Inbox));
            }
            self.toast = Some(format!("Archived “{title}”"));
        }
    }

    pub fn delete_thread(&mut self, id: usize) {
        let title = self.thread(id).title;
        self.archive_thread(id);
        self.set_section(id, Section::Deleted);
        self.toast = Some(format!("Deleted “{title}” for good"));
    }

    fn end_terminals(&mut self, id: usize) {
        if let Some(l) = self.layouts.remove(&id) {
            let mut terms = self.terms.borrow_mut();
            for t in l.tabs.iter().flat_map(|t| t.root.leaves()) {
                if let tabs::Leaf::Term(i) = t {
                    terms.remove(&i);
                }
            }
        }
        self.save_state();
    }

    /// Closing a Thread (its Conversation pane, or D in the sidebar): Archive or Delete.
    pub fn ask_close_thread(&mut self, id: usize) {
        let t = self.thread(id).clone();
        let mut note = vec![];
        let running: Vec<String> = {
            let terms = self.terms.borrow();
            self.layout_of(id).tabs.iter().flat_map(|t| t.root.leaves()).filter_map(|l| if let tabs::Leaf::Term(i) = l { terms.get(&i).map(|t| t.fg_info().0) } else { None }).filter(|p| !matches!(p.as_str(), "fish" | "bash" | "zsh" | "sh" | "nu" | "")).collect()
        };
        if t.status == Status::Working {
            note.push("⚠ The agent is still working: its turn stops.".to_string());
        }
        if id == 1 {
            note.push("⚠ 2 subagents and 1 background shell (cargo nextest) are running.".into());
        }
        if !running.is_empty() {
            note.push(format!("⚠ Terminals are running {}.", running.join(", ")));
        }
        note.push("Either way, every Terminal in this Thread closes and its processes, background shells and subagents are killed.".into());
        note.push("Archive keeps the history (unarchive or pin to bring it back). Delete is permanent.".into());
        let mut f = pages::Form { title: format!("Close “{}”?", t.title), note, fields: vec![], sel: 0, submit: pages::Mut::CloseThread(id), ok: "Close", error: None };
        let mut c = pages::Form::choice("action", "Archive", "←/→ Archive or Delete");
        c.choices = vec!["Archive", "Delete"];
        f.fields.push(c);
        self.pg.form = Some(f);
    }

    /// Unsent text in a Thread: kept per Thread, and shown as "Draft" in the sidebar.
    pub fn has_draft(&self, id: usize) -> bool {
        let key = format!("{:?}", Obj::Thread(id));
        self.drafts.get(&key).is_some_and(|s| !s.trim().is_empty()) || (self.v().obj == Obj::Thread(id) && !self.v().text.trim().is_empty())
    }

    /// A real, empty Thread in a Project: it owns tabs and panes at once.
    pub fn new_thread_in(&mut self, project: &'static str, env: &str, path: &str, prefill: Option<String>) {
        let id = self.next_id;
        self.next_id += 1;
        let mut d = self.opts[&0].clone();
        d.env = envs().iter().position(|e| e.0 == env).unwrap_or(0);
        if let Some(p) = PROJECTS.iter().position(|p| p.0 == project) {
            d.project = p;
            if p != self.project && self.project != ALL {
                self.project = p;
                self.save_state();
            }
        }
        let (prof, h) = PROFILES[d.profile];
        let env: &'static str = envs().iter().find(|e| e.0 == env).map(|e| e.0).unwrap_or("devbox");
        self.threads.insert(0, ThreadMeta { id, title: "New thread", harness: h, profile: prof, status: Status::Idle, section: Section::Active, env, branch: "main", age: "now", workflow: false, origin: None, project });
        self.opts.insert(id, d);
        self.fresh.insert(id, project);
        self.open(Obj::Thread(id));
        if let Some(t) = prefill {
            let l = t.chars().count();
            let v = self.vm();
            v.text = t;
            v.cur = l;
        }
        self.toast = Some(format!("New thread in {project} on {env} ({path}) · C-o picks a worktree · A-t opens a terminal tab"));
    }

    fn arm_quit(&mut self, key: &'static str) {
        match self.quit_arm {
            Some((at, k)) if k == key && at.elapsed() < std::time::Duration::from_secs(2) => self.quit = true,
            _ => {
                self.quit_arm = Some((std::time::Instant::now(), key));
                self.toast = Some(format!("Press {key} again to exit (steady keeps running)"));
            }
        }
    }

    fn key(&mut self, raw: KeyEvent) {
        let k = keymap::norm(raw);
        if let KeyCode::F(n) = k.code {
            if conv::proto(self, n) {
                return;
            }
        }
        match k.code {
            KeyCode::F(2) => return self.cycle_panel_mode(),
            KeyCode::F(9) => return self.toggle_edge(),
            KeyCode::F(4) => {
                self.tab_fmt = (self.tab_fmt + 1) % procicons::FORMATS.len();
                let (n, f) = procicons::FORMATS[self.tab_fmt];
                self.toast = Some(format!("Tab titles: {n} · [tabs] format = \"{f}\""));
                return;
            }
            KeyCode::F(10) => {
                self.conv_icon = (self.conv_icon + 1) % procicons::CONV_ICONS.len();
                let (n, g) = procicons::CONV_ICONS[self.conv_icon];
                self.toast = Some(format!("Conversation tab icon: {g}  {n}"));
                return;
            }
            KeyCode::F(3) => {
                self.pg.variant = (self.pg.variant + 1) % pages::VARIANTS.len();
                self.pg.drill = false;
                self.pg.expanded = None;
                self.pg.group_sel = None;
                self.toast = Some(format!("Page layout: {}", pages::VARIANTS[self.pg.variant]));
                return;
            }
            KeyCode::F(5) => {
                let p = if self.vim() { Preset::Emacs } else { Preset::Vim };
                self.keys = Keymap::new(p, self.keys_file.clone());
                self.vm().normal = false;
                self.toast = Some(format!("Keymap preset: {p:?}. Press {} for keys", if p == Preset::Vim { "?" } else { "F1" }));
                return;
            }
            KeyCode::F(6) => {
                self.phone = !self.phone;
                return;
            }
            KeyCode::F(7) => {
                let ps = config::presets();
                self.ui_idx = (self.ui_idx + 1) % (ps.len() + usize::from(self.ui_custom.is_some()));
                let mw = self.ui.mode_where;
                self.ui = if self.ui_idx < ps.len() { ps[self.ui_idx].clone() } else { self.ui_custom.clone().unwrap() };
                let _ = mw;
                self.toast = Some(format!("Statusline: {} ({})", self.ui.name, self.ui.source));
                return;
            }
            KeyCode::F(8) => {
                self.ui.mode_where = config::mode_where_cycle(self.ui.mode_where);
                self.toast = Some(format!("Vim mode indicator: {:?}", self.ui.mode_where));
                return;
            }
            _ => {}
        }
        self.toast = None;
        if self.v().help {
            let v = self.vm();
            match k.code {
                KeyCode::Char('j') | KeyCode::Down => v.help_scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => v.help_scroll = v.help_scroll.saturating_sub(1),
                _ => {
                    v.help = false;
                    v.help_scroll = 0;
                }
            }
            return;
        }
        if self.nt.is_some() {
            return newthread::key(self, raw);
        }
        if let Obj::External(_, kind) = self.v().obj.clone() {
            if k.code == KeyCode::Esc || k.code == KeyCode::Char('q') {
                if kind == "takeover" {
                    self.toast = Some("Takeover ended · caught up 2 log items written in the native TUI".into());
                }
                if self.panes.len() > 1 {
                    self.panes.remove(self.focus);
                    self.focus = 0;
                } else {
                    self.back();
                }
            }
            return;
        }
        if let Some(id) = self.focused_term() {
            return self.term_key(raw, k, id);
        }
        if self.cc.borrow().is_some() && self.tid().is_some() && self.pending.is_empty() && !k.modifiers.contains(KeyModifiers::ALT) && convcopy::key(self, raw) {
            return;
        }
        {
            let v = self.v();
            if (v.focus == Focus::Page && pages::is_page(&v.obj) && v.picker.is_none() && v.options.is_none() && self.pending.is_empty() || self.pg.form.is_some()) && pages::key(self, raw) {
                return;
            }
        }
        if self.tid() == Some(1) && self.pending.is_empty() && self.v().picker.is_none() && self.v().options.is_none() && (conv::over_key(self, k) || conv::list_key(self, k) || self.v().focus == Focus::Timeline && self.comps.get(&1).is_none_or(|c| c.psel.is_none()) && conv::key(self, k)) {
            return;
        }
        if self.pending.is_empty() && self.v().picker.is_none() && self.v().options.is_none() && self.comp_key(k) {
            return;
        }
        let chain = self.chain();
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        // In a text context, a plain character is always text. That is the whole rule.
        if chain[0].is_text() && self.pending.is_empty() && plain && matches!(k.code, KeyCode::Char(_)) {
            return self.typed(k);
        }
        let mut seq = std::mem::take(&mut self.pending);
        seq.push(k);
        match self.keys.lookup(&chain, &seq) {
            Lookup::Action(ctx, id) => self.act(ctx, id, k),
            Lookup::Prefix => self.pending = seq,
            Lookup::None if seq.len() > 1 => {}
            Lookup::None => {
                if chain[0].is_text() && k.code == KeyCode::Backspace {
                    self.typed(k);
                }
            }
        }
    }

    fn mouse(&mut self, col: u16, row: u16, kind: MouseEventKind) {
        let outside = self.modal.borrow().is_some_and(|r| !(col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height));
        if outside && matches!(kind, MouseEventKind::Down(_)) {
            // a click outside any popup closes it, and does nothing else
            let v = self.vm();
            v.picker = None;
            v.options = None;
            v.help = false;
            self.pg.form = None;
            self.nt = None;
            return;
        }
        // a drag in the conversation selects; letting go copies (as in a Terminal)
        match kind {
            MouseEventKind::Drag(MouseButton::Left) if self.cdrag.get().is_some() => {
                if let (Some((a, _)), Some(b)) = (self.cdrag.get(), convcopy::at(self, col, row)) {
                    self.cdrag.set(Some((a, b)));
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) if self.cdrag.get().is_some() => return convcopy::drag_end(self),
            _ => {}
        }
        let hit = self.hits.borrow().iter().rev().find(|(r, _)| col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height).map(|(_, h)| *h);
        self.toast = None;
        match (kind, hit) {
            // the wheel scrolls the conversation the way it scrolls a Terminal: up enters a
            // passive scroll mode, and scrolling back to the bottom leaves it
            (MouseEventKind::ScrollDown, Some(Hit::Timeline | Hit::Newest)) if self.tid() == Some(1) && self.cc.borrow().is_none() => conv::scroll(self, -3),
            (MouseEventKind::ScrollUp, Some(Hit::Timeline | Hit::Newest)) if self.tid() == Some(1) && self.cc.borrow().is_none() => conv::scroll(self, 3),
            (MouseEventKind::ScrollDown, Some(Hit::Timeline)) => {
                self.scroll(-3);
                if self.v().scroll == 0 && self.cc.borrow().as_ref().is_some_and(|c| c.passive) {
                    *self.cc.borrow_mut() = None;
                }
            }
            (MouseEventKind::ScrollUp, Some(Hit::Timeline)) => {
                if self.cc.borrow().is_none() {
                    convcopy::enter(self, true);
                }
                self.scroll(3);
            }
            (MouseEventKind::ScrollDown, Some(Hit::SideRow(_))) => self.vm().side_sel += 1,
            (MouseEventKind::ScrollUp, Some(Hit::SideRow(_))) => self.vm().side_sel = self.v().side_sel.saturating_sub(1),
            (MouseEventKind::Down(MouseButton::Left), Some(h)) => match h {
                Hit::SideRow(i) => {
                    self.vm().side_sel = i;
                    self.sidebar_open(i);
                }
                Hit::Proto(n) => self.key(KeyEvent::from(KeyCode::F(n))),
                Hit::Running(usize::MAX) => conv::toggle_list(self),
                Hit::Running(i) => {
                    self.tl.list = Some(i);
                    conv::list_key(self, KeyEvent::from(KeyCode::Enter));
                }
                Hit::Newest => self.tl.hold.set(None),
                Hit::ConvMenu(i) => conv::click_menu(self, i),
                Hit::Pop(i) => self.comp_click_item(i),
                Hit::Pend(i) => self.comp_click_pending(i),
                Hit::Composer => {
                    self.comp_click(col, row);
                    let v = self.vm();
                    v.focus = Focus::Composer;
                    v.picker = None;
                    v.options = None;
                }
                Hit::Timeline => {
                    let v = self.vm();
                    v.focus = Focus::Timeline;
                    v.options = None;
                    if let Some(p) = convcopy::at(self, col, row) {
                        self.cdrag.set(Some((p, p)));
                    }
                }
                Hit::Chip(r) => self.vm().options = Some(r),
                Hit::Toggle(t) => match t {
                    "diff" => self.diff = !self.diff,
                    "terminal" => self.toggle_panel(None),
                    "details" => self.details = !self.details,
                    "project" => self.vm().picker = Some(Picker { kind: PickerKind::Projects, query: String::new(), sel: 0 }),
                    _ => self.act(Ctx::Global, "toggle_sidebar", KeyEvent::from(KeyCode::Null)),
                },
                Hit::OptRow(r) => {
                    self.vm().options = Some(r);
                    self.option_step(r, 1);
                }
                Hit::PickRow(i) => {
                    self.vm().picker.as_mut().unwrap().sel = i;
                    self.picker_act("accept");
                }
                Hit::Send => self.send(false),
                Hit::Pane(..) => {}
                Hit::Tab(i) => {
                    if let Some(tid) = self.tid() {
                        let l = self.layout_of(tid);
                        let leaf = l.tabs.get(i).map(|t| t.focus).unwrap_or(tabs::Leaf::Conv);
                        self.focus_leaf(tid, i, leaf);
                    }
                }
                Hit::NewTab => self.tab_act("new_tab", KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)),
                Hit::PageRow(i) => pages::click_row(self, i),
                Hit::Link(i) => {
                    let url = self.links.borrow().get(i).cloned().unwrap_or_default();
                    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                    let ok = std::process::Command::new(opener).arg(&url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().is_ok();
                    self.toast = Some(format!("{} {url}", if ok { "Opened" } else { "No browser here; real stead asks the local steady to open" }));
                }
                Hit::NewRow(i) => {
                    let (q, prefill) = self.nt.as_ref().map(|n| (n.query.clone(), n.prefill.clone())).unwrap_or_default();
                    if let Some(r) = newthread::rows(&q).get(i).cloned() {
                        newthread::choose(self, r, 0, prefill);
                    }
                }
                Hit::PageTab(i) => {
                    let v = self.vm();
                    v.tab = i;
                    v.sel = 0;
                    v.focus = Focus::Page;
                    self.pg.drill = false;
                    self.pg.expanded = None;
                    self.pg.group_sel = None;
                }
            },
            _ => {}
        }
    }

    // ---------- composer text editing ----------

    fn chars(&self) -> Vec<char> {
        self.v().text.chars().collect()
    }
    fn set_text(&mut self, c: Vec<char>, cur: usize) {
        let v = self.vm();
        v.text = c.iter().collect();
        v.cur = cur.min(v.text.chars().count());
    }
    fn word_fwd(c: &[char], i: usize) -> usize {
        let mut j = i;
        while j < c.len() && !c[j].is_whitespace() {
            j += 1;
        }
        while j < c.len() && c[j].is_whitespace() {
            j += 1;
        }
        j
    }
    fn word_back(c: &[char], i: usize) -> usize {
        let mut j = i;
        while j > 0 && c[j - 1].is_whitespace() {
            j -= 1;
        }
        while j > 0 && !c[j - 1].is_whitespace() {
            j -= 1;
        }
        j
    }

    fn typed(&mut self, k: KeyEvent) {
        if let Some(p) = self.vm().picker.as_mut() {
            match k.code {
                KeyCode::Char(c) => {
                    p.query.push(c);
                    p.sel = 0;
                }
                KeyCode::Backspace => {
                    p.query.pop();
                    p.sel = 0;
                    if p.query.is_empty() && matches!(p.kind, PickerKind::Slash { .. }) {
                        self.vm().picker = None;
                    }
                }
                _ => {}
            }
            return;
        }
        let qopen = matches!(self.v().obj, Obj::Thread(2)) && !self.answered.contains(&2);
        let empty = self.v().text.is_empty();
        let mut c = self.chars();
        let cur = self.v().cur.min(c.len());
        match k.code {
            KeyCode::Char(ch @ ('/' | '$')) if empty && !qopen => self.vm().picker = Some(Picker { kind: PickerKind::Slash { skills_only: ch == '$' }, query: ch.to_string(), sel: 0 }),
            KeyCode::Char(ch @ '1'..='3') if empty && qopen => self.answer(["vendor Zig", "prebuilt", "both"][ch as usize - '1' as usize]),
            KeyCode::Char(ch) => {
                c.insert(cur, ch);
                self.set_text(c, cur + 1);
            }
            KeyCode::Backspace if cur > 0 => {
                c.remove(cur - 1);
                self.set_text(c, cur - 1);
            }
            _ => {}
        }
    }

    fn edit(&mut self, id: &str) {
        let mut c = self.chars();
        let n = c.len();
        let cur = self.v().cur.min(n);
        let normal = self.v().normal;
        // in NORMAL the cursor sits on a char, so it can't go past the last one
        let clamp = |i: usize| if normal { i.min(n.saturating_sub(1)) } else { i.min(n) };
        match id {
            "left" => self.vm().cur = cur.saturating_sub(1),
            "right" => self.vm().cur = clamp(cur + 1),
            "word_fwd" => self.vm().cur = clamp(Self::word_fwd(&c, cur)),
            "word_back" => self.vm().cur = Self::word_back(&c, cur),
            "word_end" => {
                let mut j = cur + 1;
                while j < n && c[j].is_whitespace() {
                    j += 1;
                }
                while j + 1 < n && !c[j + 1].is_whitespace() {
                    j += 1;
                }
                self.vm().cur = clamp(j);
            }
            "line_start" => self.vm().cur = 0,
            "line_end" => self.vm().cur = clamp(n),
            "del_char" if n == 0 && !normal => self.arm_quit("Ctrl-D"),
            "del_char" if cur < n => {
                c.remove(cur);
                let l = c.len();
                self.set_text(c, if normal { cur.min(l.saturating_sub(1)) } else { cur });
            }
            "del_word" | "change_word" => {
                // dw takes the trailing space; cw stops at the end of the word, as in vim
                let e = if id == "del_word" {
                    Self::word_fwd(&c, cur)
                } else {
                    let mut j = cur;
                    while j < n && !c[j].is_whitespace() {
                        j += 1;
                    }
                    j
                };
                c.drain(cur..e);
                self.set_text(c, cur);
                if id == "change_word" {
                    self.vm().normal = false;
                }
            }
            "del_back_word" => {
                let s = Self::word_back(&c, cur);
                c.drain(s..cur);
                self.set_text(c, s);
            }
            "del_start" => {
                c.drain(..cur);
                self.set_text(c, 0);
            }
            "del_end" | "change_end" | "kill_end" => {
                c.truncate(cur);
                let l = c.len();
                self.set_text(c, if id == "del_end" { l.saturating_sub(1) } else { l });
                if id == "change_end" {
                    self.vm().normal = false;
                }
            }
            "del_line" | "change_line" => {
                self.set_text(vec![], 0);
                if id == "change_line" {
                    self.vm().normal = false;
                }
            }
            "insert" => self.vm().normal = false,
            "append" => {
                let v = self.vm();
                v.normal = false;
                v.cur = (cur + 1).min(n);
            }
            "insert_start" => {
                let v = self.vm();
                v.normal = false;
                v.cur = 0;
            }
            "append_end" => {
                let v = self.vm();
                v.normal = false;
                v.cur = n;
            }
            "history_prev" | "history_next" => {
                let h = history();
                let i = match (self.v().hist, id) {
                    (None, "history_prev") => Some(0),
                    (Some(i), "history_prev") => Some((i + 1).min(h.len() - 1)),
                    (Some(0), _) | (None, _) => None,
                    (Some(i), _) => Some(i - 1),
                };
                self.vm().hist = i;
                let t: Vec<char> = i.map(|i| h[i]).unwrap_or("").chars().collect();
                let l = t.len();
                self.set_text(t, l.saturating_sub(1));
            }
            _ => {}
        }
    }

    // ---------- actions ----------

    fn act(&mut self, ctx: Ctx, id: &'static str, k: KeyEvent) {
        let ctx = if ctx == Ctx::View { Ctx::Global } else { ctx };
        let digit = if let KeyCode::Char(c @ '1'..='9') = k.code { c as usize - '1' as usize } else { 0 };
        match (ctx, id) {
            (Ctx::Global, "edit_pending") => self.edit_pending(true),
            (Ctx::Global, "edit_pending_newer") => self.edit_pending(false),
            (Ctx::Global, "send_other") => self.send_other(),
            (Ctx::Global, "help") => self.vm().help = true,
            (Ctx::Global, "running") => conv::toggle_list(self),
            (Ctx::Leader, "subagents") if self.tid() == Some(1) => conv::toggle_list(self),
            (Ctx::Leader, "activity") if self.tid() == Some(1) => {
                conv::proto(self, 8);
            }
            (Ctx::Global | Ctx::Leader, "palette") => self.vm().picker = Some(Picker { kind: PickerKind::Palette, query: String::new(), sel: 0 }),
            (Ctx::Global, "new_thread") => self.new_thread(),
            (Ctx::Global, "threads") => self.vm().picker = Some(Picker { kind: PickerKind::Palette, query: String::new(), sel: 0 }),
            (Ctx::Global, "projects") => self.vm().picker = Some(Picker { kind: PickerKind::Projects, query: String::new(), sel: 0 }),
            (Ctx::Global, "needs_you") => self.open(Obj::Inbox),
            (Ctx::Global, "detach") => self.quit = true,
            (Ctx::Global, "thread_n") => {
                let order = self.thread_order();
                if let Some(t) = order.get(digit) {
                    self.open(Obj::Thread(*t));
                }
            }
            (Ctx::Global, "last_thread") => {
                if let Some(t) = self.last_thread {
                    self.open(Obj::Thread(t));
                }
            }
            (Ctx::Global, a @ ("next_attention" | "prev_attention")) => {
                let order: Vec<usize> = self.thread_order().into_iter().filter(|t| matches!(self.thread(*t).status, Status::NeedsYou | Status::Limited | Status::Failed | Status::Idle) || self.inbox.iter().any(|n| n.thread == Some(*t))).collect();
                if order.is_empty() {
                    return;
                }
                let cur = self.tid().and_then(|i| order.iter().position(|x| *x == i));
                let n = order.len();
                let next = match (cur, a) {
                    (Some(c), "next_attention") => (c + 1) % n,
                    (Some(c), _) => (c + n - 1) % n,
                    (None, _) => 0,
                };
                self.open(Obj::Thread(order[next]));
            }
            (Ctx::Global, a @ ("prev_project" | "next_project")) => {
                // cycle All Projects and the active projects, in picker order
                let ring: Vec<usize> = std::iter::once(ALL).chain(self.project_order("").into_iter().filter(|i| self.project_active(PROJECTS[*i].0))).collect();
                let cur = ring.iter().position(|p| *p == self.project).unwrap_or(0);
                let n = ring.len();
                let next = ring[if a == "next_project" { (cur + 1) % n } else { (cur + n - 1) % n }];
                self.switch_project(next);
                self.toast = Some(format!("Project: {}", self.pname()));
            }
            (Ctx::Global, "prev_tab" | "next_tab" | "new_tab" | "toggle_panel" | "pane_left" | "pane_right" | "pane_up" | "pane_down" | "split_right" | "split_down" | "close_split" | "zoom" | "scroll_mode" | "quick_select" | "edit_scrollback") => self.tab_act(id, k),
            (Ctx::Global, "sidebar" | "focus_sidebar") => {
                let v = self.vm();
                if v.focus == Focus::Sidebar {
                    v.focus = if matches!(v.obj, Obj::Thread(_) | Obj::Draft) { Focus::Composer } else { Focus::Page };
                } else {
                    v.focus = Focus::Sidebar;
                    self.sidebar_shown = true;
                }
            }
            (Ctx::Global, "toggle_sidebar") => {
                self.sidebar_shown = !self.sidebar_shown;
                let shown = self.sidebar_shown;
                let v = self.vm();
                if !shown && v.focus == Focus::Sidebar {
                    v.focus = if matches!(v.obj, Obj::Thread(_) | Obj::Draft) { Focus::Composer } else { Focus::Page };
                }
                self.toast = Some(if self.sidebar_shown { "Sidebar shown".into() } else { format!("Sidebar hidden · {} or the icon top-left brings it back", self.first_key(Ctx::Global, "toggle_sidebar")) });
            }
            (Ctx::Global, "focus_timeline") => {
                if self.tid().is_some() {
                    self.vm().focus = Focus::Timeline
                }
            }
            (Ctx::Global, "focus_composer") => {
                let v = self.vm();
                if matches!(v.obj, Obj::Thread(_) | Obj::Draft) {
                    v.focus = Focus::Composer;
                }
            }
            (Ctx::Global, "cycle_focus") => {
                let thread = self.tid().is_some();
                let v = self.vm();
                v.focus = match v.focus {
                    Focus::Sidebar if thread => Focus::Timeline,
                    Focus::Sidebar => Focus::Composer,
                    Focus::Timeline => Focus::Composer,
                    _ => Focus::Sidebar,
                };
                if v.focus == Focus::Sidebar {
                    self.sidebar_shown = true;
                }
            }
            (Ctx::Global | Ctx::Leader, "options") => {
                if self.oid().is_some() {
                    self.vm().options = Some(0)
                }
            }
            (Ctx::Global, "cycle_mode") => {
                let Some(id) = self.oid() else { return };
                let o = self.opts.get_mut(&id).unwrap();
                let pos = MODE_CYCLE.iter().position(|m| *m == o.mode).map(|p| (p + 1) % MODE_CYCLE.len()).unwrap_or(0);
                o.mode = MODE_CYCLE[pos];
                self.toast = Some(match o.mode {
                    0 => "Supervised: asks before edits and commands".into(),
                    1 => "⏵⏵ Accept edits on".into(),
                    _ => "⏸ Plan mode on".into(),
                });
            }
            (Ctx::Global, "stop" | "ctrl_c") if self.tid() == Some(1) && self.tl.sim.live().is_some() && !(id == "ctrl_c" && self.v().focus == Focus::Composer && !self.v().normal && self.vim()) => {
                self.tl.sim.stop();
                conv::tick(self, 0.0);
                self.toast = Some("Stopped the running Turn".into());
            }
            (Ctx::Global, "stop") => self.toast = Some("Stopped the running turn".into()),
            (Ctx::Global, "ctrl_c") => {
                let working = self.tid().is_some_and(|t| self.thread(t).status == Status::Working && !self.stopped.contains(&t));
                let v = self.vm();
                if v.focus == Focus::Composer && !v.normal && self.keys.preset == Preset::Vim {
                    // first press: leave INSERT, as in vim
                    self.vm().normal = true;
                } else if working && self.v().text.is_empty() {
                    if let Some(t) = self.tid() {
                        self.stopped.insert(t);
                    }
                    self.toast = Some("Stopped the running turn · C-c again to quit".into());
                } else if self.v().focus == Focus::Composer && !self.v().text.is_empty() {
                    let v = self.vm();
                    v.text.clear();
                    v.cur = 0;
                    self.toast = Some("Cleared (it's in history: k brings it back)".into());
                } else {
                    self.arm_quit("Ctrl-C");
                }
            }
            (Ctx::Global, "ctrl_d") => {
                if self.v().text.is_empty() {
                    self.arm_quit("Ctrl-D");
                }
            }
            (Ctx::Global, "prev_thread") | (Ctx::Global, "next_thread") => {
                let order = self.thread_order();
                let cur = self.tid().and_then(|i| order.iter().position(|x| *x == i));
                let n = order.len();
                let next = match (cur, id) {
                    (Some(c), "next_thread") => (c + 1) % n,
                    (Some(c), _) => (c + n - 1) % n,
                    (None, _) => 0,
                };
                self.open(Obj::Thread(order[next]));
            }
            (Ctx::Global, "quit") => self.quit = true,

            (Ctx::Leader, "model") => self.vm().picker = Some(Picker { kind: PickerKind::Model, query: String::new(), sel: 0 }),
            (Ctx::Leader, "effort") => {
                if let Some(id) = self.oid() {
                    let n = efforts(self.harness_of(id)).len();
                    let o = self.opts.get_mut(&id).unwrap();
                    o.effort = (o.effort + 1) % n;
                    self.toast = Some(format!("Effort: {}", self.effort_of(id)));
                }
            }
            (Ctx::Leader, "toggle_sidebar") => self.act(Ctx::Global, "toggle_sidebar", k),
            (Ctx::Leader, "toggle_diff") => self.diff = !self.diff,
            (Ctx::Leader, "toggle_terminal") => self.toggle_panel(None),
            (Ctx::Leader, "toggle_details") => self.details = !self.details,
            (Ctx::Leader, "needs_you") => self.open(Obj::Inbox),
            (Ctx::Leader, "workflows") => self.open(Obj::Workflows),
            (Ctx::Leader, "settings") => self.open(Obj::Settings),
            (Ctx::Leader, "prs") => self.open(Obj::Prs),
            (Ctx::Leader, "issues") => self.open(Obj::Issues),
            (Ctx::Leader, "usage") => self.open(Obj::Usage),
            (Ctx::Leader, "files") => self.vm().picker = Some(Picker { kind: PickerKind::Files, query: String::new(), sel: 0 }),
            (Ctx::Leader, "takeover") => self.takeover(),
            (Ctx::Leader, "subagents") => self.vm().picker = Some(Picker { kind: PickerKind::Palette, query: "◇".into(), sel: 0 }),
            (Ctx::Leader, "activity") => {
                self.activity = (self.activity + 1) % 3;
                self.toast = Some(["Activity: show all", "Activity: hide successful tool calls", "Activity: Zen"][self.activity as usize].into());
            }
            (Ctx::Leader, "implement") => self.toast = Some("Implement: leaves plan mode and starts the turn with the plan".into()),
            (Ctx::Leader, "resume_now") => self.toast = Some("Resume now: retrying the turn".into()),
            (Ctx::Leader, "resume_reset") => {
                self.limit_armed = !self.limit_armed;
                self.toast = Some(if self.limit_armed { "Resume at reset: armed for 14:00".into() } else { "Resume at reset: off".into() });
            }

            (Ctx::List, _) => self.list_act(id),
            (Ctx::Sidebar, "back") => {
                let v = self.vm();
                v.focus = if matches!(v.obj, Obj::Thread(_) | Obj::Draft) { Focus::Composer } else { Focus::Page };
            }
            (Ctx::Sidebar, "fold") => {
                let entries = self.sidebar_entries();
                let cur = self.v().side_sel.min(entries.len().saturating_sub(1));
                let sec = entries[cur].section;
                if let Some(g) = entries.iter().position(|e| e.kind == "group" && e.section == sec) {
                    let name = entries[g].section;
                    if !self.collapsed.remove(name) {
                        self.collapsed.insert(name.to_string());
                    }
                    // folding from inside moves the cursor to the group, so z or Enter reopens it
                    self.vm().side_sel = g;
                    self.save_state();
                }
            }
            (Ctx::Sidebar, a @ ("pin" | "archive" | "close_thread")) => {
                let e = self.sidebar_entries().get(self.v().side_sel).cloned();
                if let Some(Entry { target: Target::Obj(Obj::Thread(tid)), title, .. }) = e {
                    match (a, self.thread(tid).section) {
                        // pinning an archived Thread brings it back, pinned
                        ("pin", Section::Pinned) => self.set_section(tid, Section::Active),
                        ("pin", _) => self.set_section(tid, Section::Pinned),
                        ("archive", Section::Archived) => self.set_section(tid, Section::Active),
                        ("archive", _) => return self.archive_thread(tid),
                        _ => return self.ask_close_thread(tid),
                    }
                    self.toast = Some(format!("{a}: {title}"));
                }
            }

            (Ctx::Timeline, "scroll_down") => self.scroll(-1),
            (Ctx::Timeline, "scroll_up") => self.scroll(1),
            (Ctx::Timeline, "half_down") => self.scroll(-10),
            (Ctx::Timeline, "half_up") => self.scroll(10),
            (Ctx::Timeline, "top") => self.vm().scroll = 999,
            (Ctx::Timeline, "bottom") => self.vm().scroll = 0,
            (Ctx::Timeline, "write") => {
                let v = self.vm();
                v.focus = Focus::Composer;
                v.normal = false;
            }
            (Ctx::Timeline, "expand") => {
                let v = self.vm();
                v.expanded = !v.expanded;
            }
            (Ctx::Timeline, "answer") => {
                if self.tid() == Some(2) && !self.answered.contains(&2) {
                    self.answer(["vendor Zig", "prebuilt", "both"][digit.min(2)])
                }
            }
            (Ctx::Timeline, a @ ("allow" | "allow_thread" | "deny")) => {
                if self.tid() == Some(1) && self.inbox.iter().any(|n| n.id == 1) {
                    self.inbox.retain(|n| n.id != 1);
                    self.toast = Some(format!("git push {}", match a { "allow" => "allowed once", "allow_thread" => "allowed for this Thread", _ => "denied" }));
                } else {
                    self.toast = Some("No approval pending here".into());
                }
            }
            (Ctx::Timeline, "open_pr") => self.toast = Some("gh pr view 57 --web".into()),
            (Ctx::Timeline, "queue") | (Ctx::Compose, "edit_queue") => {
                self.with_comp(|_, c| c.psel = c.pend.len().checked_sub(1));
            }

            (Ctx::Compose, "send") | (Ctx::ComposeNormal, "send") => self.send(false),
            (Ctx::Compose, "interrupt") => self.send(true),
            (Ctx::Compose, "queue_msg") => {
                if let Some(id) = self.tid() {
                    let m = std::mem::take(&mut self.vm().text);
                    self.vm().cur = 0;
                    if !m.is_empty() {
                        self.queues.entry(id).or_default().push(m);
                        self.toast = Some("Queued: sends when the turn ends".into());
                    }
                }
            }
            (Ctx::Compose, "normal") => {
                let v = self.vm();
                v.normal = true;
                v.cur = v.cur.saturating_sub(1);
            }
            (Ctx::Compose, "del_word") => self.edit("del_back_word"),
            (Ctx::Compose | Ctx::ComposeNormal, e) if e != "to_timeline" => self.edit(e),
            (Ctx::ComposeNormal, "to_timeline") => {
                if self.tid().is_some() {
                    self.vm().focus = Focus::Timeline;
                }
            }

            (Ctx::Queue, _) => self.queue_act(id),
            (Ctx::Picker, _) => self.picker_act(id),
            (Ctx::Options, _) => {
                let row = self.v().options.unwrap_or(0);
                let n = self.oid().map(|i| self.option_rows(i).len()).unwrap_or(1);
                match id {
                    "down" => self.vm().options = Some((row + 1) % n),
                    "up" => self.vm().options = Some((row + n - 1) % n),
                    "next" => self.option_step(row, 1),
                    "prev" => self.option_step(row, -1),
                    _ => self.vm().options = None,
                }
            }
            (Ctx::Inbox, "back") | (Ctx::Settings, "back") | (Ctx::Subagent, "back") => self.back(),
            (Ctx::Inbox, _) => self.inbox_act(id, digit),
            (Ctx::Settings, _) => self.settings_act(id),
            (Ctx::Terminal, "back") => self.leave_terminal(),
            (Ctx::Subagent, "stop") => self.toast = Some("Stopped the subagent".into()),
            (Ctx::Subagent, "background") => self.toast = Some("Sent to background".into()),
            _ => self.toast = Some(format!("{}.{id} isn't wired in the prototype", ctx.name())),
        }
    }

    fn scroll(&mut self, d: i32) {
        let v = self.vm();
        v.scroll = (v.scroll as i32 + d).clamp(0, 999) as u16;
    }

    fn list_act(&mut self, id: &str) {
        let side = self.v().focus == Focus::Sidebar;
        let n = if side { self.sidebar_entries().len() } else { self.page_len() };
        let cur = if side { self.v().side_sel } else { self.v().sel };
        let new = match id {
            "down" => (cur + 1).min(n - 1),
            "up" => cur.saturating_sub(1),
            "top" => 0,
            "bottom" => n - 1,
            "half_down" => (cur + 10).min(n - 1),
            "half_up" => cur.saturating_sub(10),
            "search" => return self.vm().picker = Some(Picker { kind: PickerKind::Palette, query: String::new(), sel: 0 }),
            "open" => {
                if side {
                    return self.sidebar_open(cur);
                }
                return self.page_open(cur);
            }
            _ => cur,
        };
        if side {
            self.vm().side_sel = new;
        } else {
            self.vm().sel = new;
        }
    }

    fn sidebar_open(&mut self, i: usize) {
        match self.sidebar_entries().get(i).map(|e| e.target.clone()) {
            Some(Target::Obj(o)) => self.open(o),
            Some(Target::Toast(s)) => self.toast = Some(s),
            Some(Target::NewThread) => self.new_thread(),
            Some(Target::Palette) => self.vm().picker = Some(Picker { kind: PickerKind::Palette, query: String::new(), sel: 0 }),
            Some(Target::Projects) => self.vm().picker = Some(Picker { kind: PickerKind::Projects, query: String::new(), sel: 0 }),
            Some(Target::Group(g)) => {
                if !self.collapsed.remove(g) {
                    self.collapsed.insert(g.to_string());
                }
                self.save_state();
            }
            _ => {}
        }
    }

    fn page_open(&mut self, i: usize) {
        match self.v().obj {
            Obj::Inbox => {
                if let Some(t) = self.inbox.get(i).and_then(|n| n.thread) {
                    self.open(Obj::Thread(t))
                }
            }
            Obj::Workflows => self.toast = Some(format!("Run “{}”: the Run view is for the pages prototype", runs()[i.min(3)].name)),
            Obj::Settings => self.toast = Some("Edit inline; saved through steady with compare-and-swap".into()),
            _ => {}
        }
    }

    fn queue_act(&mut self, id: &str) {
        let Some(tid) = self.tid() else { return };
        let q = self.v().qsel.unwrap_or(0);
        let queue = self.queues.entry(tid).or_default();
        match id {
            "up" => self.vm().qsel = Some(q.saturating_sub(1)),
            "down" => self.vm().qsel = if q + 1 < queue.len() { Some(q + 1) } else { None },
            "move_up" if q > 0 => {
                queue.swap(q, q - 1);
                self.vm().qsel = Some(q - 1);
            }
            "move_down" if q + 1 < queue.len() => {
                queue.swap(q, q + 1);
                self.vm().qsel = Some(q + 1);
            }
            "edit" => {
                let m = queue.remove(q);
                let l = m.chars().count();
                let v = self.vm();
                v.text = m;
                v.cur = l;
                v.qsel = None;
                v.focus = Focus::Composer;
                v.normal = false;
            }
            "cancel" => {
                queue.remove(q);
                let n = queue.len();
                self.vm().qsel = if n == 0 { None } else { Some(q.min(n - 1)) };
            }
            _ => {
                let v = self.vm();
                v.qsel = None;
                v.focus = Focus::Composer;
            }
        }
    }

    fn picker_act(&mut self, id: &str) {
        let p = self.v().picker.clone().unwrap();
        let items = self.palette_items(&p);
        let v = self.vm();
        let pk = v.picker.as_mut().unwrap();
        match id {
            "down" => pk.sel = (pk.sel + 1).min(items.len().saturating_sub(1)),
            "up" => pk.sel = pk.sel.saturating_sub(1),
            "cancel" => v.picker = None,
            "accept" => {
                let Some((_, _, act)) = items.get(pk.sel).cloned() else { return };
                v.picker = None;
                match act {
                    PAct::Open(o) => self.open(o),
                    PAct::Project(i) => {
                        let inactive = i != ALL && !self.project_active(PROJECTS[i].0);
                        self.switch_project(i);
                        if !inactive {
                            self.toast = Some(format!("Switched to {}", self.pname()));
                        }
                    }
                    PAct::Model(i) => {
                        if let Some(id) = self.oid() {
                            self.opts.get_mut(&id).unwrap().model = i;
                        }
                    }
                    PAct::Act("new_thread") => self.new_thread(),
                    PAct::Act("projects") => self.vm().picker = Some(Picker { kind: PickerKind::Projects, query: String::new(), sel: 0 }),
                    PAct::Act("options") => self.act(Ctx::Global, "options", KeyEvent::from(KeyCode::Null)),
                    PAct::Act(_) => self.act(Ctx::Leader, "model", KeyEvent::from(KeyCode::Null)),
                    PAct::Slash(c) => {
                        if c == "/model" {
                            return self.act(Ctx::Leader, "model", KeyEvent::from(KeyCode::Null));
                        }
                        if c.starts_with('$') {
                            let t = format!("{c} ");
                            let l = t.chars().count();
                            let v = self.vm();
                            v.text = t;
                            v.cur = l;
                        } else {
                            self.toast = Some(format!("{c} on this Thread"));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn inbox_act(&mut self, id: &str, digit: usize) {
        if self.v().obj == Obj::Workflows {
            return;
        }
        let sel = self.v().sel.min(self.inbox.len().saturating_sub(1));
        let Some(item) = self.inbox.get(sel).cloned() else { return };
        let how = match (item.kind, id) {
            ("Approval", "allow_once") => "allowed once",
            ("Approval", "allow_thread") => "allowed for this Thread",
            ("Approval", "deny") => "denied",
            ("Question", "answer") => item.options.get(digit).copied().unwrap_or("?"),
            ("Run ask", "allow_once") => "yes",
            ("Run ask", "deny") => "no",
            _ => return self.toast = Some(format!("{} doesn't take that answer", item.kind)),
        };
        self.inbox.retain(|n| n.id != item.id);
        if let Some(t) = item.thread {
            self.answered.insert(t);
        }
        self.toast = Some(format!("{} → {how}", item.kind));
    }

    fn settings_act(&mut self, id: &str) {
        let sel = self.v().sel;
        let tab = self.v().tab;
        match id {
            "next_tab" | "prev_tab" => {
                let v = self.vm();
                v.tab = if id == "next_tab" { (tab + 1) % 5 } else { (tab + 4) % 5 };
                v.sel = 0;
            }
            "override" if tab == 1 => {
                self.overrides.insert(env_settings()[sel].0);
            }
            "clear" if tab == 1 => {
                self.overrides.remove(env_settings()[sel].0);
            }
            "toggle" if tab == 4 => {
                let e = self.device_keep.entry(sel).or_insert(false);
                *e = !*e;
            }
            _ => self.toast = Some("Not on this tab".into()),
        }
    }

    fn send(&mut self, interrupt: bool) {
        if self.v().obj == Obj::Draft {
            if self.v().text.is_empty() {
                return;
            }
            let title = Box::leak(std::mem::take(&mut self.vm().text).into_boxed_str());
            let id = self.next_id;
            self.next_id += 1;
            let d = self.opts[&0].clone();
            let (prof, h) = PROFILES[d.profile];
            let branch: &'static str = match d.base {
                0 => "main",
                2 => "fix/worktree-race",
                3 => "wt/spool",
                _ => "main",
            };
            self.threads.insert(0, ThreadMeta { id, title, harness: h, profile: prof, status: Status::Working, section: Section::Active, env: envs()[d.env].0, branch, age: "now", workflow: false, origin: None, project: "stead" });
            self.opts.insert(id, d.clone());
            self.open(Obj::Thread(id));
            self.toast = Some(match d.base {
                0 => "Created in the project's main checkout; the agent may branch or make a worktree as it goes".into(),
                1 => "Created in a new worktree; the agent names its branch after the first turn".into(),
                _ => format!("Created on {branch}"),
            });
            return;
        }
        let Some(id) = self.tid() else { return };
        let m0 = self.v().text.clone();
        if !m0.is_empty() {
            self.drafts.remove(&format!("{:?}", Obj::Thread(id)));
            let msg: &'static str = Box::leak(m0.clone().into_boxed_str());
            if self.fresh.remove(&id).is_some() {
                // the first message makes it a real Thread: titled (then named), and working
                let title: &'static str = Box::leak(m0.chars().take(48).collect::<String>().into_boxed_str());
                if let Some(t) = self.thread_mut(id) {
                    t.title = title;
                    t.status = Status::Working;
                }
                self.sent.entry(id).or_default().push(msg);
                let v = self.vm();
                v.text.clear();
                v.cur = 0;
                self.toast = Some("Started · the title updates once the thread is named".into());
                return;
            }
            if self.thread(id).section == Section::Archived {
                if let Some(t) = self.thread_mut(id) {
                    t.section = Section::Active;
                }
                self.toast = Some("Sent · the thread moved back to Active".into());
            }
            if id >= 100 {
                self.sent.entry(id).or_default().push(msg);
            }
        }
        let t = self.thread(id).clone();
        let m = std::mem::take(&mut self.vm().text);
        let v = self.vm();
        v.cur = 0;
        v.normal = false;
        if id == 2 && !self.answered.contains(&2) {
            if !m.is_empty() {
                self.answer(&m);
            }
            return;
        }
        if m.is_empty() {
            return;
        }
        let h = self.harness_of(id);
        self.toast = Some(if t.status == Status::Working {
            if interrupt {
                "Interrupted the turn and sent your message".into()
            } else if h.can_steer() {
                "Steered into the running turn".into()
            } else {
                self.queues.entry(id).or_default().push(m);
                format!("{} can't steer: queued", h.tag().0)
            }
        } else {
            "Sent; turn started".into()
        });
    }

    fn answer(&mut self, a: &str) {
        self.answered.insert(2);
        self.inbox.retain(|n| n.id != 2);
        self.toast = Some(format!("Answered “{a}”; steering is enabled again"));
    }
}

struct Counter<W>(W, std::rc::Rc<std::cell::Cell<usize>>);
impl<W: std::io::Write> std::io::Write for Counter<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.1.set(self.1.get() + b.len());
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

struct Args {
    cwd: Option<String>,
    state: Option<String>,
    preset: Option<Preset>,
    keys: Option<(String, String)>,
    ui: Option<UiConfig>,
    snap: Option<String>,
    size: (u16, u16),
}

fn read_opt(flag: Option<String>, default_name: &str) -> Option<(String, String)> {
    let p = flag.unwrap_or_else(|| std::env::var("XDG_CONFIG_HOME").map(|x| format!("{x}/stead/{default_name}")).unwrap_or_else(|_| format!("{}/.config/stead/{default_name}", std::env::var("HOME").unwrap_or_default())));
    std::fs::read_to_string(&p).ok().map(|t| (p, t))
}

fn args() -> Args {
    let mut a = Args { cwd: None, state: None, preset: None, keys: None, ui: None, snap: None, size: (150, 42) };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (mut keys, mut ui) = (None, None);
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--emacs" => a.preset = Some(Preset::Emacs),
            "--cwd" => {
                i += 1;
                a.cwd = Some(argv[i].clone());
            }
            "--state" => {
                i += 1;
                a.state = Some(argv[i].clone());
            }
            "--vim" => a.preset = Some(Preset::Vim),
            "--keys" => {
                i += 1;
                keys = Some(argv[i].clone());
            }
            "--ui" => {
                i += 1;
                ui = Some(argv[i].clone());
            }
            "--size" => {
                i += 1;
                let (w, h) = argv[i].split_once('x').unwrap();
                a.size = (w.parse().unwrap(), h.parse().unwrap());
            }
            "--snap" => {
                i += 1;
                a.snap = Some(argv[i].clone());
            }
            _ => {}
        }
        i += 1;
    }
    a.keys = read_opt(keys, "keys.toml");
    a.ui = read_opt(ui, "ui.toml").map(|(p, t)| config::from_toml(&p, &t).unwrap_or_else(|e| panic!("{p}: {e}")));
    a
}

/// `--snap "keys #label …"`: replay keys (keymap syntax, `SP` for space, `@x,y` for a click)
/// on a test backend and print each `#label`ed frame.
fn snap(app: &mut App, script: &str, size: (u16, u16)) {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.0, size.1)).unwrap();
    for tok in script.split_whitespace() {
        app.narrow_hint = ui::focused_width(app, size.0) < ui::NARROW;
        term.draw(|f| ui::draw(f, app)).unwrap();
        if let Some(label) = tok.strip_prefix('#') {
            println!("===== {label}");
            let b = term.backend().buffer().clone();
            for y in 0..b.area.height {
                let line: String = (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect();
                println!("{}", line.trim_end());
            }
            continue;
        }
        if let Some(xy) = tok.strip_prefix('@') {
            let (x, y) = xy.split_once(',').unwrap();
            let (x, y) = (x.parse().unwrap(), y.parse().unwrap());
            if !app.term_mouse(x, y, MouseEventKind::Down(MouseButton::Left), false) {
                app.mouse(x, y, MouseEventKind::Down(MouseButton::Left));
            }
            continue;
        }
        if let Some(text) = tok.strip_prefix("'") {
            // type text into whatever has focus; '_' is a space
            for c in text.replace('_', " ").chars() {
                app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            continue;
        }
        if let Some(n) = tok.strip_prefix("~").and_then(|n| n.parse::<f64>().ok()) {
            // `~12`: 12 seconds of the script
            conv::skip(app, n * 1e3);
            continue;
        }
        if tok == "~" {
            std::thread::sleep(std::time::Duration::from_millis(700));
            app.reap();
            continue;
        }
        let tok = if tok == "SP" { "Space" } else { tok };
        match keymap::parse_key(tok) {
            Some(k) => app.key(k),
            None => eprintln!("bad key {tok}"),
        }
    }
}

fn main() -> std::io::Result<()> {
    let a = args();
    let mut app = App::new(a.preset, a.keys, a.ui);
    // snapshots stay pure unless given a state file; the real run persists by default
    app.state_path = a.state.clone().or_else(|| if a.snap.is_none() { Some(std::env::var("XDG_STATE_HOME").map(|x| format!("{x}/stead-conversation-prototype/state.toml")).unwrap_or_else(|_| format!("{}/.local/state/stead-conversation-prototype/state.toml", std::env::var("HOME").unwrap_or_default()))) } else { None });
    app.load_state();
    let cwd = a.cwd.clone().unwrap_or_else(|| std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default());
    app.start_in(&cwd);
    if app.restored > 0 {
        app.toast = Some(format!("Restored {} terminals in their tabs and splits. The shells restarted: the prototype has no holder (real stead reattaches)", app.restored));
    }
    if app.layouts.is_empty() {
        // a Thread with a terminal tab already open, so there's something to flip to
        let spec = app.spec_for(1, false);
        let t = app.new_term(spec);
        let mut l = tabs::ThreadLayout::default();
        l.tabs.push(tabs::Tab::of(tabs::Leaf::Term(t)));
        app.layouts.insert(1, l);
    }
    conv::load(&mut app);
    if std::env::args().any(|a| a == "--bench") {
        conv::bench(&mut app);
        return Ok(());
    }
    if let Some(s) = a.snap {
        snap(&mut app, &s, a.size);
        return Ok(());
    }
    ratatui::run(|_| {
        // count what's written, for the redraw cost in the bottom bar
        let sent = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(Counter(std::io::BufWriter::new(std::io::stdout()), sent.clone())))?;
        let mut last = std::time::Instant::now();
        let mut drawn = last;
        let mut dirty = true;
        let (mut since, mut frames) = (last, 0);
        let mut cursor = None;
        crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture, crossterm::event::EnableBracketedPaste)?;
        // reports C-Enter and S-Enter where the terminal can
        let kitty = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        if kitty {
            crossterm::execute!(std::io::stdout(), crossterm::event::PushKeyboardEnhancementFlags(crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        }
        while !app.quit {
            let w = terminal.size()?.width;
            app.narrow_hint = ui::focused_width(&app, w) < ui::NARROW;
            let now = std::time::Instant::now();
            conv::tick(&mut app, now.duration_since(last).as_secs_f64().min(0.25) * 1e3);
            last = now;
            // other Threads and real Terminals keep the old 16 ms loop
            let every = if app.tid() == Some(1) && app.terms.borrow().is_empty() | (app.layout_of(1).active == 0 && !app.layout_of(1).panel_shown()) { conv::frame_ms(&app.tl) } else { 16.0 };
            if dirty || now.duration_since(drawn).as_secs_f64() * 1e3 >= every {
                terminal.draw(|f| ui::draw(f, &app))?;
                drawn = now;
                dirty = false;
                frames += 1;
            }
            let el = now.duration_since(since).as_secs_f64();
            if el >= 1.0 {
                app.tl.bytes = sent.replace(0) as f64 / el / 1e3;
                app.tl.fps = f64::from(frames) / el;
                (since, frames) = (now, 0);
            }
            use crossterm::cursor::SetCursorStyle as Cs;
            if cursor != Some(app.v().normal) {
                cursor = Some(app.v().normal);
                crossterm::execute!(std::io::stdout(), if app.v().normal { Cs::SteadyBlock } else { Cs::SteadyBar })?;
            }
            // terminals update on their own, so poll instead of blocking
            if !event::poll(std::time::Duration::from_millis(8))? {
                app.reap();
                continue;
            }
            dirty = true;
            match event::read()? {
                Event::Key(k) if k.is_press() || k.kind == crossterm::event::KeyEventKind::Repeat => app.key(k),
                Event::Mouse(m) => {
                    if !app.term_mouse(m.column, m.row, m.kind, m.modifiers.contains(KeyModifiers::SHIFT)) {
                        app.mouse(m.column, m.row, m.kind);
                    }
                }
                Event::Paste(p) => {
                    if let Some(id) = app.focused_term() {
                        app.terms.borrow_mut().get_mut(&id).unwrap().paste(&p);
                    } else {
                        app.comp_paste(&p);
                    }
                }
                _ => {}
            }
            app.reap();
        }
        app.save_state();
        if kitty {
            crossterm::execute!(std::io::stdout(), crossterm::event::PopKeyboardEnhancementFlags)?;
        }
        crossterm::execute!(std::io::stdout(), crossterm::cursor::SetCursorStyle::DefaultUserShape, crossterm::event::DisableMouseCapture, crossterm::event::DisableBracketedPaste)?;
        Ok(())
    })
}
