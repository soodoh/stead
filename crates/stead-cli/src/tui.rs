//! Runs the [`App`] in a terminal: feeds it what happens, carries out its effects, and
//! draws it.

use std::cell::RefCell;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::{ClipboardSelection, ClipboardType, CopyToClipboard};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use stead_client::{Client, ClientEvent};
use stead_protocol::request::MAX_ATTACHMENT_LEN;
use stead_protocol::{Timestamp, Ulid};
use stead_vt::ClipboardTarget;

use crate::app::{App, AppInput, DirEntry, Effect, Exit, LocalFile, Media, PathEntry, TAIL, Topic};
use crate::clipboard::{self, Clipped};
use crate::config::{
    ClientFiles, ClientStateFile, ConfigError, ConfigFile, Edit, EditError, Revision,
};
use crate::connect::{Connections, EnvironmentEvent, EnvironmentName};
use crate::opener::{self, LocalImage, OpenKind, Opener};
use crate::outer_palette::OuterPalette;
use crate::render;
use crate::render::terminal::ClipboardWrite;
use crate::terminal_input;
use crate::terminal_io::TerminalIo;

/// How long to wait for terminal input before looking for client state events. The two come
/// from different places, and nothing waits for both at once.
const POLL: Duration = Duration::from_millis(16);

/// How many client state events are taken in before the screen is drawn again.
const BATCH: usize = 1000;

/// Callback scanning a directory for git repositories up to `depth` (1–3).
pub type RootScanner<'a> = dyn Fn(&str, u8) -> Result<Vec<String>, String> + 'a;

/// What the app's effects act on.
#[derive(Clone, Copy)]
pub struct Outside<'a> {
    /// The connection to Steady.
    pub client: &'a Client,
    /// What this Device remembers.
    pub client_state: &'a ClientStateFile,
    /// The user's settings.
    pub config: &'a RefCell<ConfigFile>,
    /// Opens a web address in the user's browser.
    pub open_url: &'a dyn Fn(&str) -> io::Result<()>,
    /// Opens a local file path in the system's viewer.
    pub open_path: &'a dyn Fn(&Path) -> io::Result<()>,
    /// Inspects a local markdown image path in place without copying it.
    pub inspect_image: &'a dyn Fn(&Path) -> LocalImage,
    /// Scans a directory for git repositories up to `depth` (1–3) for the welcome wizard.
    pub scan_root: &'a RootScanner<'a>,
    /// Lists immediate subdirectories of a directory for the welcome wizard.
    pub list_dirs: &'a dyn Fn(&str) -> Result<Vec<DirEntry>, String>,
    /// Raises the terminal app after routing a notification click.
    pub raise_terminal: &'a dyn Fn(Option<&str>) -> io::Result<()>,
    /// Puts text on the user's clipboard.
    pub copy: &'a dyn Fn(&str) -> io::Result<()>,
    /// Reads the clipboard of the machine that `stead` runs on, or says why it can't.
    pub read_clipboard: &'a dyn Fn() -> Result<Clipped, String>,
    /// Lists a directory of that machine, for "Attach file…".
    pub list_files: &'a dyn Fn(&Path) -> Result<Vec<PathEntry>, String>,
    /// Puts what a program in a Terminal copied on this clipboard of the user's.
    pub copy_for_program: &'a dyn Fn(&ClipboardWrite) -> io::Result<()>,
    /// Starts the local Steady, which stopped on request.
    pub start_steady: &'a dyn Fn(),
}

/// Feeds `app` one input, and carries out what it asks. Returns why the app is done, once it is.
pub fn feed(app: &mut App, input: AppInput, outside: Outside<'_>) -> Option<Exit> {
    let effects = app.handle(input);
    carry_out(app, effects, outside)
}

/// Carries out what `app` asks. Returns why the app is done, once it is.
pub fn carry_out(app: &mut App, effects: Vec<Effect>, outside: Outside<'_>) -> Option<Exit> {
    let Outside {
        client,
        client_state,
        config,
        open_url,
        open_path,
        inspect_image,
        scan_root,
        list_dirs,
        raise_terminal,
        copy,
        read_clipboard,
        list_files,
        copy_for_program,
        start_steady,
    } = outside;
    for effect in effects {
        match effect {
            Effect::Request(body) => {
                let id = client.request(body.clone());
                app.requested(id, body);
            }
            Effect::Subscribe(topic) => {
                let id = match &topic {
                    Topic::EnvironmentIndex => client.subscribe_environment_index(),
                    Topic::ThreadLog(thread_id) => {
                        client.subscribe_thread_log_tail(thread_id.clone(), TAIL)
                    }
                    Topic::Terminal(terminal_id, size) => {
                        client.attach_terminal(terminal_id.clone(), *size)
                    }
                };
                app.subscribed(&topic, id);
            }
            Effect::Unsubscribe(id) => client.unsubscribe(id),
            Effect::ResizeTerminal(id, size) => client.resize_terminal(id, size),
            Effect::TerminalInput(id, bytes) => client.terminal_input(id, &bytes),
            Effect::LoadOlder(id) => client.load_older(id, TAIL),
            Effect::Remember(memory) => {
                if let Err(error) = client_state.update(|state| memory.apply(state)) {
                    app.not_remembered(&error.to_string());
                }
            }
            Effect::Configure { base, edits } => {
                let result = configure(&mut config.borrow_mut(), base, &edits);
                // What the file says now, with whatever else has changed in it.
                let input = config_input(&config.borrow());
                if let Some(exit) = feed(app, input, outside) {
                    return Some(exit);
                }
                let effects = app.configured(result);
                if let Some(exit) = carry_out(app, effects, outside) {
                    return Some(exit);
                }
            }
            Effect::Copy(text) => {
                if let Err(error) = copy(&text) {
                    app.not_copied(&error.to_string());
                }
            }
            Effect::ReadClipboard => {
                let effects = app.clipboard_read(read_clipboard());
                if let Some(exit) = carry_out(app, effects, outside) {
                    return Some(exit);
                }
            }
            Effect::ReadFiles { id, choices } => {
                let (choice, files) = read_files(&choices);
                let effects = app.files_read(id, choice, files);
                if let Some(exit) = carry_out(app, effects, outside) {
                    return Some(exit);
                }
            }
            Effect::ListFiles(directory) => {
                let entries = list_files(&directory);
                app.files_listed(&directory, entries);
            }
            Effect::CopyForProgram(write) => {
                if let Err(error) = copy_for_program(&write) {
                    app.not_copied(&error.to_string());
                }
            }
            Effect::OpenUrl(url) => {
                if let Err(error) = open_url(&url) {
                    app.not_opened(&error.to_string());
                }
            }
            Effect::OpenPath(path) => {
                if let Err(error) = open_path(&path) {
                    app.path_not_opened(&error.to_string());
                }
            }
            Effect::InspectImage(path) => {
                let image = inspect_image(&path);
                app.local_image_inspected(path, image);
            }
            Effect::ScanProjectRoot {
                request_id,
                path,
                depth,
            } => {
                let result = scan_root(&path, depth);
                app.project_root_scanned(request_id, path, depth, result);
            }
            Effect::ListDirectories { request_id, path } => {
                let result = list_dirs(&path);
                app.directories_listed(request_id, path, result);
            }
            Effect::RaiseTerminal { activation_token } => {
                let _ = raise_terminal(activation_token.as_deref());
            }
            Effect::StartSteady => start_steady(),
            Effect::Exit(exit) => return Some(exit),
        }
    }
    None
}

/// Makes the edits to `config`: for the version `base` alone, or without one on top of whatever else
/// has changed in the file meanwhile. After a conflict, `config` is what the file says now.
fn configure(
    config: &mut ConfigFile,
    base: Option<Revision>,
    edits: &[Edit],
) -> Result<(), EditError> {
    match config.edit(base.unwrap_or(config.revision()), edits) {
        Err(EditError::Conflict) => {
            config.reload();
            match base {
                Some(_) => Err(EditError::Conflict),
                None => config.edit(config.revision(), edits),
            }
        }
        done => done,
    }
}

/// The input that tells the app what `config` says now.
pub fn config_input(config: &ConfigFile) -> AppInput {
    AppInput::Config {
        loaded: Box::new(config.current().clone()),
        error: config.error().map(ConfigError::summary),
        text: config.text().to_owned(),
        revision: config.revision(),
    }
}

/// What has the terminal do the same as the program did.
fn copy_for_program(write: &ClipboardWrite) -> CopyToClipboard<&[u8]> {
    let destination = match write.target {
        ClipboardTarget::Primary => ClipboardType::Primary,
        ClipboardTarget::Selection => ClipboardType::Other('s'),
        _ => ClipboardType::Clipboard,
    };
    CopyToClipboard {
        content: &write.text,
        destination: ClipboardSelection(vec![destination]),
    }
}

/// The IANA name of the time zone that this machine is in, or UTC where it has none to give.
fn time_zone() -> String {
    let zone = jiff::tz::TimeZone::system();
    zone.iana_name().unwrap_or("UTC").to_owned()
}

fn tick() -> AppInput {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = i64::try_from(since_epoch.as_millis())
        .ok()
        .and_then(Timestamp::from_unix_millis);
    AppInput::Tick(now.expect("the clock is in a year that has four digits"))
}

/// Expands a leading `~` or `~/` using `home`.
pub(crate) fn expand_home(path: &str, home: Option<&str>) -> PathBuf {
    if path == "~"
        && let Some(home) = home
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home
    {
        return Path::new(home).join(rest);
    }
    PathBuf::from(path)
}

/// Maximum number of directories visited when live-previewing a Project root.
const MAX_PREVIEW_DIRS: usize = 500;

/// Maximum number of directory entries collected per directory during live preview.
const MAX_PREVIEW_ENTRIES: usize = 1_000;

/// Scans `path` for git repositories up to `depth` (clamped to `1..=3`), skipping hidden
/// directories, symlinks, `.git` files, and nested repositories.
pub fn scan_project_root(path: &str, depth: u8, home: Option<&str>) -> Result<Vec<String>, String> {
    let expanded = expand_home(path, home);
    if !expanded.is_absolute() {
        return Err(format!(
            "`{path}` must be an absolute path or start with `~/`"
        ));
    }
    if expanded.parent().is_none() {
        return Err("cannot preview filesystem root `/` — choose a subdirectory".to_owned());
    }
    let canonical =
        fs::canonicalize(&expanded).map_err(|error| format!("cannot read `{path}`: {error}"))?;
    if !canonical.is_dir() {
        return Err(format!("`{path}` is not a directory"));
    }
    if canonical.parent().is_none() {
        return Err("cannot preview filesystem root `/` — choose a subdirectory".to_owned());
    }
    let max_depth = depth.clamp(1, 3);
    let mut repos = Vec::new();
    let mut visited = 0;
    walk_root(&canonical, "", 1, max_depth, &mut visited, &mut repos);
    Ok(repos)
}

fn walk_root(
    dir: &Path,
    prefix: &str,
    level: u8,
    max_depth: u8,
    visited: &mut usize,
    repos: &mut Vec<String>,
) {
    if *visited >= MAX_PREVIEW_DIRS {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read_dir
        .take(MAX_PREVIEW_ENTRIES)
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *visited >= MAX_PREVIEW_DIRS {
            return;
        }
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        *visited += 1;
        let name_str = name.to_string_lossy();
        let rel = if prefix.is_empty() {
            name_str.into_owned()
        } else {
            format!("{prefix}/{name_str}")
        };
        let entry_path = entry.path();
        match fs::symlink_metadata(entry_path.join(".git")) {
            Ok(meta) if meta.is_dir() => repos.push(rel),
            Ok(_) => {}
            Err(_) if level < max_depth => {
                walk_root(&entry_path, &rel, level + 1, max_depth, visited, repos);
            }
            Err(_) => {}
        }
    }
}

/// Lists immediate non-hidden subdirectories of `path`, marking direct git repositories.
pub fn list_directories(path: &str, home: Option<&str>) -> Result<Vec<DirEntry>, String> {
    let expanded = expand_home(path, home);
    let canonical =
        fs::canonicalize(&expanded).map_err(|error| format!("cannot read `{path}`: {error}"))?;
    if !canonical.is_dir() {
        return Err(format!("`{path}` is not a directory"));
    }
    let read_dir =
        fs::read_dir(&canonical).map_err(|error| format!("cannot read `{path}`: {error}"))?;
    let mut entries = Vec::new();
    for entry in read_dir.filter_map(Result::ok) {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let entry_path = entry.path();
        if !fs::metadata(&entry_path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let is_git_repo = fs::symlink_metadata(entry_path.join(".git")).is_ok();
        entries.push(DirEntry {
            name: name.to_string_lossy().into_owned(),
            path: entry_path.to_string_lossy().into_owned(),
            is_git_repo,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// How many entries of a directory "Attach file…" lists at most.
const MAX_LISTED_FILES: usize = 10_000;

/// What `directory` has, by name.
pub fn list_files(directory: &Path) -> Result<Vec<PathEntry>, String> {
    let cannot =
        |error: io::Error| format!("cannot read `{}`: {error}", directory.to_string_lossy());
    let mut entries: Vec<_> = fs::read_dir(directory)
        .map_err(cannot)?
        .take(MAX_LISTED_FILES)
        .filter_map(Result::ok)
        .map(|entry| PathEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir()),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Reads the files of the first of `choices` whose paths all have one, and returns its place with
/// what was read. Without one, nothing is read, and what is wrong with the first path of the last
/// choice that has no file stands for it.
fn read_files(choices: &[Vec<PathBuf>]) -> (usize, Vec<Result<LocalFile, String>>) {
    let has_all = |paths: &Vec<PathBuf>| paths.iter().all(|path| path.is_file());
    if let Some(at) = choices.iter().position(has_all) {
        let files = choices[at].iter().map(|path| read_file(path));
        return (at, files.collect());
    }
    let last = choices.len().saturating_sub(1);
    let paths = choices.get(last).into_iter().flatten();
    let missing = paths.filter(|path| !path.is_file()).take(1);
    (last, missing.map(|path| read_file(path)).collect())
}

/// Reads the file at `path`, whose content stays unread if it is too large to attach.
pub fn read_file(path: &Path) -> Result<LocalFile, String> {
    let shown = path.to_string_lossy();
    let cannot = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => format!("There is no file at {shown}"),
        _ => format!("cannot read {shown}: {error}"),
    };
    // A pipe or a device could be read without end.
    let metadata = fs::metadata(path).map_err(cannot)?;
    if !metadata.is_file() {
        return Err(format!("{shown} isn't a file"));
    }
    let mut file = fs::File::open(path).map_err(cannot)?;
    let mut bytes = Vec::new();
    let most = MAX_ATTACHMENT_LEN as u64 + 1;
    file.by_ref()
        .take(most)
        .read_to_end(&mut bytes)
        .map_err(cannot)?;
    let media = match opener::sniff_content(&bytes) {
        Some("application/pdf") => Media::Pdf,
        Some(_) => Media::Image,
        None => Media::Other,
    };
    let size = metadata.len().max(bytes.len() as u64);
    if size > MAX_ATTACHMENT_LEN as u64 {
        bytes = Vec::new();
    }
    let name = path.file_name().unwrap_or_default();
    Ok(LocalFile {
        name: name.to_string_lossy().into_owned(),
        media,
        size,
        bytes,
    })
}

/// Runs the TUI on `connections`, whose local Environment has just been welcomed as
/// `environment_id`, for a `stead` started in `cwd`. The terminal is put back before it returns.
pub(crate) fn run(
    connections: &Connections,
    environment_id: Ulid,
    cwd: String,
    force_welcome: bool,
) -> io::Result<Exit> {
    let client = connections
        .local()
        .ok_or_else(|| io::Error::other("there is no local Environment"))?;
    let files = ClientFiles::from_env()?;
    let config = RefCell::new(ConfigFile::open(files.config));
    let client_state = ClientStateFile::new(files.client_state);
    // What can't be read is as good as forgotten. If it can't be written either, the app says so.
    let home = std::env::var("HOME").ok();
    let loaded_state = client_state.load().unwrap_or_default();
    let open_welcome = force_welcome || !loaded_state.welcome_done;
    let mut app = App::new(cwd, loaded_state)
        .with_home(home.clone())
        .with_time_zone(time_zone())
        .with_ssh(opener::is_ssh())
        .with_welcome(open_welcome);

    let opener = Opener::default();
    let home_ref = home.as_deref();
    let outside = Outside {
        client,
        client_state: &client_state,
        config: &config,
        open_url: &|url| opener.open(url),
        open_path: &|path| opener.open_path(path),
        inspect_image: &opener::probe_local_image,
        scan_root: &|path, depth| scan_project_root(path, depth, home_ref),
        list_dirs: &|path| list_directories(path, home_ref),
        raise_terminal: &|token| {
            opener.raise_with(
                &config.borrow().current().config.terminal.raise_command,
                token,
            )
        },
        // With OSC 52, which reaches the clipboard of the terminal's machine, also over SSH.
        copy: &|text| execute!(io::stdout(), CopyToClipboard::to_clipboard_from(text)),
        read_clipboard: &clipboard::read,
        list_files: &list_files,
        copy_for_program: &|write| execute!(io::stdout(), copy_for_program(write)),
        start_steady: &|| connections.start_steady(),
    };

    let terminal_io = TerminalIo::enter()?;
    let mut outer_palette = OuterPalette::default();
    let ask = |outer_palette: &mut OuterPalette| {
        execute!(io::stdout(), Print(outer_palette.ask(Instant::now())))
    };
    ask(&mut outer_palette)?;
    let mut cursor_style = SetCursorStyle::DefaultUserShape;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let connected = AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Connected { environment_id },
    });
    for input in [
        tick(),
        config_input(&config.borrow()),
        AppInput::Tty(Event::Resize(size.width, size.height)),
        connected,
    ] {
        if let Some(exit) = feed(&mut app, input, outside) {
            return Ok(exit);
        }
    }

    let events = connections.events();
    let mut last_tick = Instant::now();
    let mut wait = Duration::ZERO;
    loop {
        terminal.draw(|frame| render::draw(frame, &app.view()))?;
        app.drawn();
        let style = render::cursor_style(&app.view(), terminal.get_frame().area().as_size());
        if style != cursor_style {
            terminal_io.set_cursor_style(style)?;
            cursor_style = style;
        }
        let mut due = app.tick_after();

        while !app.needs_draw() {
            let mut is_fed = false;
            while event::poll(wait)? {
                wait = Duration::ZERO;
                is_fed = true;
                let mut event = event::read()?;
                if let Event::Key(key) = &mut event {
                    *key = terminal_input::pressed(*key, terminal_io.has_enhanced_keys());
                    // How long the next key is waited for counts from now.
                    if last_tick.elapsed() >= POLL {
                        feed(&mut app, tick(), outside);
                    }
                }
                if let Some(exit) = feed(&mut app, AppInput::Tty(event), outside) {
                    return Ok(exit);
                }
            }
            wait = POLL;
            loop {
                match terminal_io.reports().try_recv() {
                    Ok(report) if outer_palette.report(report, Instant::now()) => {
                        ask(&mut outer_palette)?
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        return Err(io::Error::other("the terminal is gone"));
                    }
                }
            }
            if let Some(palette) = outer_palette.poll(Instant::now()) {
                feed(&mut app, AppInput::Palette(palette), outside);
            }
            for taken in 1..=BATCH {
                let event = match events.try_recv() {
                    Ok(event) => event,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        return Err(io::Error::other("the connection to Steady has ended"));
                    }
                };
                is_fed = true;
                // Advance the clock while still disconnected so time spent offline or suspended
                // isn't charged to post-reconnect timers once Connected arrives.
                if matches!(event.event, ClientEvent::Connected { .. })
                    && let Some(exit) = feed(&mut app, tick(), outside)
                {
                    return Ok(exit);
                }
                if let Some(exit) = feed(&mut app, AppInput::Environment(event), outside) {
                    return Ok(exit);
                }
                if taken == BATCH {
                    // More may be waiting.
                    wait = Duration::ZERO;
                }
            }
            if is_fed {
                due = app.tick_after();
            }
            if last_tick.elapsed() >= due {
                last_tick = Instant::now();
                feed(&mut app, tick(), outside);
                due = app.tick_after();
                if config.borrow_mut().poll(Instant::now()) {
                    let input = config_input(&config.borrow());
                    feed(&mut app, input, outside);
                }
                if let Some((kind, failure)) = opener.take_failure() {
                    match kind {
                        OpenKind::Url => app.not_opened(&failure),
                        OpenKind::Path => app.path_not_opened(&failure),
                    }
                }
                if let Some(failure) = connections.take_start_failure() {
                    app.not_started(&failure);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{list_directories, scan_project_root};

    #[test]
    fn scan_project_root_rejects_relative_and_filesystem_root() {
        assert!(
            scan_project_root("Projects", 1, Some("/home/owner"))
                .unwrap_err()
                .contains("absolute path")
        );
        assert!(
            scan_project_root("/", 3, Some("/home/owner"))
                .unwrap_err()
                .contains("filesystem root")
        );
    }

    #[test]
    fn list_directories_includes_symlink_dirs_and_git_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root: PathBuf =
            std::env::temp_dir().join(format!("stead-list-dirs-{}-{nanos}", std::process::id()));
        let real_target = root.join("real-target");
        let worktree = root.join("linked-worktree");
        let link = root.join("symlink-repo");
        fs::create_dir_all(real_target.join(".git")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: /elsewhere/.git/worktrees/wt\n",
        )
        .unwrap();
        symlink(&real_target, &link).unwrap();

        let entries = list_directories(root.to_str().unwrap(), None).unwrap();
        let _ = fs::remove_dir_all(&root);

        let by_name: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.is_git_repo))
            .collect();
        assert_eq!(
            by_name,
            vec![
                ("linked-worktree", true),
                ("real-target", true),
                ("symlink-repo", true),
            ]
        );
    }
}
