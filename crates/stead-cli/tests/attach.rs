//! Attaching files: the chips of a composer and the files that they stand for, and how `stead`
//! attaches them from the clipboard, pasted paths, `@` and "Attach file…", against a fake Steady.

mod common;

use std::fs;
use std::path::PathBuf;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    CWD, Log, THREAD, asked, assert_hides, assert_shows, click_on, control, create, is_snapshot,
    set_turn, started, type_text, user,
};
use common::scratch::Scratch;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_cli::app::PathEntry;
use stead_cli::clipboard::Clipped;
use stead_cli::composer::{Composer, KeyContext, NewFile};
use stead_cli::config::Chips;
use stead_cli::keymap::Preset;
use stead_client::ClientEvent;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::request::{
    ErrorCode, FileSearchMatch, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::thread_log::{ContentRef, ItemId, StoredAttachment, ThreadId};

type Driver = AppDriver<SteadTui>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";
const PDF: &[u8] = b"%PDF-1.7\n%%EOF\n";

fn image(name: &str) -> NewFile {
    NewFile {
        name: name.to_owned(),
        is_image: true,
    }
}

fn file(name: &str) -> NewFile {
    NewFile {
        name: name.to_owned(),
        is_image: false,
    }
}

fn stored(content_ref: &str, name: &str, media_type: &str) -> StoredAttachment {
    StoredAttachment {
        content_ref: ContentRef::new(content_ref),
        name: name.to_owned(),
        media_type: media_type.to_owned(),
        size: 4,
        dimensions: None,
    }
}

fn png(content_ref: &str, name: &str) -> StoredAttachment {
    stored(content_ref, name, "image/png")
}

fn pdf(content_ref: &str, name: &str) -> StoredAttachment {
    stored(content_ref, name, "application/pdf")
}

fn press(composer: &mut Composer, code: KeyCode) {
    let context = KeyContext {
        width: 60,
        chips: &Chips::default(),
        history: &[],
    };
    composer.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &context);
}

fn names(files: &[StoredAttachment]) -> Vec<&str> {
    files.iter().map(|file| file.name.as_str()).collect()
}

#[test]
fn a_file_is_a_chip_at_the_cursor_which_takes_the_file_with_it() {
    let mut composer = Composer::with_text(Preset::Vim, "see ");
    let (first, label) = composer.insert_file(&image("shot.png"));
    assert_eq!(label, "[Image 1]");
    let (second, label) = composer.insert_file(&file("report.pdf"));
    assert_eq!(label, "[report.pdf]");
    assert_eq!(composer.text(), "see [Image 1][report.pdf]");
    assert_eq!(composer.uploading(), Some("shot.png"));
    assert!(composer.attachments().is_empty());

    assert!(composer.stored(second, pdf("b", "report.pdf")));
    assert!(composer.stored(first, png("a", "shot.png")));
    assert_eq!(composer.uploading(), None);
    // In the order of the chips, whichever was stored first.
    assert_eq!(names(&composer.attachments()), ["shot.png", "report.pdf"]);

    // Backspace takes the whole chip, and its file with it.
    press(&mut composer, KeyCode::Backspace);
    assert_eq!(composer.text(), "see [Image 1]");
    assert_eq!(names(&composer.attachments()), ["shot.png"]);

    // Undo brings both back.
    press(&mut composer, KeyCode::Esc);
    press(&mut composer, KeyCode::Char('u'));
    assert_eq!(composer.text(), "see [Image 1][report.pdf]");
    assert_eq!(names(&composer.attachments()), ["shot.png", "report.pdf"]);
}

#[test]
fn labels_are_told_apart() {
    let mut composer = Composer::new(Preset::Vim);
    let labels = [
        image("a.png"),
        image("b.png"),
        file("notes [v2].txt"),
        file("notes [v2].txt"),
    ]
    .map(|new| composer.insert_file(&new).1);
    assert_eq!(
        labels,
        [
            "[Image 1]",
            "[Image 2]",
            "[notes (v2).txt]",
            "[notes (v2).txt 2]"
        ]
    );
}

#[test]
fn pasted_paths_turn_into_chips_as_a_step_of_their_own() {
    let mut composer = Composer::with_text(Preset::Vim, "see ");
    let pasted = composer.paste("/tmp/a.png /tmp/b.pdf ");
    assert_eq!(&composer.text()[pasted.clone()], "/tmp/a.png /tmp/b.pdf ");
    composer.replace_with_files(pasted, &[(0..10, image("a.png")), (11..21, file("b.pdf"))]);
    assert_eq!(composer.text(), "see [Image 1] [b.pdf] ");
    assert_eq!(composer.cursor(), composer.text().len());

    press(&mut composer, KeyCode::Esc);
    press(&mut composer, KeyCode::Char('u'));
    assert_eq!(composer.text(), "see /tmp/a.png /tmp/b.pdf ");
    assert!(composer.uploading().is_none());
}

#[test]
fn a_saved_text_and_its_files_make_chips_again() {
    let mut composer = Composer::with_text(
        Preset::Vim,
        "[Image 1] and @assets/logo.png against [spec.pdf]",
    );
    composer.set_attachments(vec![
        png("a", "Image 1.png"),
        png("b", "logo.png"),
        pdf("c", "spec.pdf"),
        // Nothing in the text stands for it, as with one from another client.
        pdf("d", "other.pdf"),
    ]);
    assert_eq!(
        names(&composer.attachments()),
        ["Image 1.png", "logo.png", "spec.pdf", "other.pdf"]
    );

    // Each chip is one character to delete, and takes its file.
    press(&mut composer, KeyCode::Backspace);
    assert_eq!(composer.text(), "[Image 1] and @assets/logo.png against ");
    assert_eq!(
        names(&composer.attachments()),
        ["Image 1.png", "logo.png", "other.pdf"]
    );
    press(&mut composer, KeyCode::Home);
    press(&mut composer, KeyCode::Delete);
    assert_eq!(names(&composer.attachments()), ["logo.png", "other.pdf"]);
}

#[test]
fn files_that_come_before_their_text_find_their_chips_once_it_is_there() {
    let mut composer = Composer::new(Preset::Vim);
    composer.attach([png("a", "Image 1.png")]);
    composer.restore("look at [Image 1]");
    press(&mut composer, KeyCode::Backspace);
    assert_eq!(composer.text(), "look at ");
    assert!(composer.attachments().is_empty());
}

#[test]
fn a_file_that_cannot_be_stored_leaves_the_text() {
    let mut composer = Composer::with_text(Preset::Vim, "see ");
    let (id, _) = composer.insert_file(&image("a.png"));
    composer.insert(" now");
    assert!(composer.forget_upload(id));
    assert_eq!(composer.text(), "see  now");
    assert_eq!(composer.cursor(), composer.text().len());
    assert_eq!(composer.uploading(), None);
    assert!(!composer.forget_upload(id));
}

/// What Steady makes of an upload.
fn uploaded(name: &str, bytes: &[u8]) -> StoredAttachment {
    let media_type = if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(b"%PDF") {
        "application/pdf"
    } else {
        "application/octet-stream"
    };
    StoredAttachment {
        content_ref: ContentRef::new(format!("ref-{name}")),
        name: name.to_owned(),
        media_type: media_type.to_owned(),
        size: bytes.len() as u64,
        dimensions: None,
    }
}

fn record(cwd: &str, extra: Value) -> Value {
    let mut record = json!({
        "cwd": cwd,
        "title": "Fix the build",
        "profile": "claude",
        "harness": "claude",
        "project_id": "stead",
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    let fields = extra.as_object().cloned().unwrap_or_default();
    record.as_object_mut().unwrap().extend(fields);
    record
}

/// A Steady with a Thread in `cwd`, which stores uploads, saves Drafts, takes messages and finds
/// `found` for any `@` search.
fn a_steady(cwd: &str, extra: Value, found: &'static [&'static str]) -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": cwd, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.upsert_index_record("thread", THREAD, record(cwd, extra));
    steady.append_thread_log(&ThreadId::new(THREAD), []);
    steady.respond_with(move |body, _| {
        Some(Outcome::Result(match body {
            RequestBody::AttachmentUpload { name, bytes } => ResponseBody::AttachmentUploaded {
                attachment: uploaded(name, bytes),
            },
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            RequestBody::FileSearch { query, .. } => ResponseBody::FileSearchResults {
                matches: found
                    .iter()
                    .filter(|path| path.contains(query.as_str()))
                    .map(|path| FileSearchMatch {
                        path: (*path).to_owned(),
                        score: 100,
                    })
                    .collect(),
                truncated: false,
            },
            _ => return None,
        }))
    });
    steady
}

fn open_with(steady: &FakeSteady, tui: SteadTui) -> Driver {
    let mut driver = AppDriver::new(tui, steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    driver
}

fn open(steady: &FakeSteady) -> Driver {
    open_with(steady, SteadTui::new(CWD))
}

/// `stead` on a Thread whose clipboard has this.
fn open_with_clipboard(steady: &FakeSteady, clipped: Result<Clipped, String>) -> Driver {
    let tui = SteadTui::new(CWD).with_clipboard(move || clipped.clone());
    open_with(steady, tui)
}

fn clipped_image() -> Result<Clipped, String> {
    Ok(Clipped::Image {
        extension: "png",
        bytes: PNG.to_vec(),
    })
}

fn upload(name: &str, bytes: &[u8]) -> RequestBody {
    RequestBody::AttachmentUpload {
        name: name.to_owned(),
        bytes: bytes.to_vec(),
    }
}

fn uploads(steady: &FakeSteady) -> Vec<RequestBody> {
    let asked = asked(steady).into_iter();
    asked
        .filter(|body| matches!(body, RequestBody::AttachmentUpload { .. }))
        .collect()
}

/// The message that is sent with these files.
fn send_with(text: &str, files: &[&str]) -> RequestBody {
    let mut body = RequestBody::thread_send(ThreadId::new(THREAD), text);
    if let RequestBody::ThreadSend { attachments, .. } = &mut body {
        *attachments = refs(files);
    }
    body
}

fn refs(files: &[&str]) -> Vec<ContentRef> {
    let refs = files
        .iter()
        .map(|name| ContentRef::new(format!("ref-{name}")));
    refs.collect()
}

/// Types an `@` search, and waits for what each letter finds.
fn search(driver: &mut Driver, typed: &str) {
    for typed in typed.chars() {
        driver.key(KeyCode::Char(typed));
        driver.wait_for_response();
    }
}

/// Presses `Enter`, and returns the message that goes out.
fn send(driver: &mut Driver, steady: &FakeSteady) -> RequestBody {
    driver.key(KeyCode::Enter);
    steady
        .wait_for_request(|body| matches!(body, RequestBody::ThreadSend { .. }))
        .body
}

/// A directory with an image, a PDF, a text file and one that is too large.
fn files() -> Scratch {
    let scratch = Scratch::new("attach");
    fs::write(scratch.root.join("shot.png"), PNG).unwrap();
    fs::write(scratch.root.join("My Spec.pdf"), PDF).unwrap();
    fs::write(scratch.root.join("notes.txt"), "notes").unwrap();
    fs::create_dir(scratch.root.join("docs")).unwrap();
    fs::write(scratch.root.join("docs/plan.md"), "plan").unwrap();
    let mut large = PNG.to_vec();
    large.resize(10 * 1024 * 1024 + 1, 0);
    fs::write(scratch.root.join("large.png"), large).unwrap();
    scratch
}

fn at(scratch: &Scratch, name: &str) -> String {
    scratch.root.join(name).to_str().unwrap().to_owned()
}

#[test]
fn control_v_attaches_the_image_on_the_clipboard_in_both_presets() {
    let keys = [
        (None, control('v')),
        (Some("preset = \"emacs\"\n"), control('v')),
        // Where a terminal passes `Cmd+V` on.
        (None, KeyEvent::new(KeyCode::Char('v'), KeyModifiers::SUPER)),
    ];
    for (config, key) in keys {
        let steady = a_steady(CWD, json!({}), &[]);
        let mut driver = open_with_clipboard(&steady, clipped_image());
        if let Some(config) = config {
            driver.save_config(&format!("[keys]\n{config}"));
        }
        type_text(&mut driver, "look at ");
        driver.key(key);
        assert_shows(&driver, "look at  \u{f03e} Image 1 ");
        driver.wait_for_response();
        assert_eq!(uploads(&steady), [upload("Image 1.png", PNG)]);

        let sent = send(&mut driver, &steady);
        assert_eq!(sent, send_with("look at [Image 1]", &["Image 1.png"]));
    }
}

#[test]
fn control_v_in_normal_and_an_empty_paste_read_the_clipboard_too() {
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.paste("");
    driver.wait_for_response();
    driver.key(KeyCode::Esc);
    driver.key(control('v'));
    driver.wait_for_response();
    assert_eq!(
        uploads(&steady),
        [upload("Image 1.png", PNG), upload("Image 2.png", PNG)]
    );
}

#[test]
fn control_v_pastes_the_text_on_the_clipboard() {
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, Ok(Clipped::Text("two\r\nlines".to_owned())));
    driver.key(control('v'));
    assert_eq!(send(&mut driver, &steady), send_with("two\nlines", &[]));
}

#[test]
fn a_clipboard_that_cannot_be_read_says_why() {
    let why = "wl-paste isn't installed (package wl-clipboard)";
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, Err(why.to_owned()));
    driver.key(control('v'));
    assert_shows(
        &driver,
        "The clipboard can't be read: wl-paste isn't installed",
    );
    assert_shows(&driver, "(package wl-clipboard).");
    assert_hides(&driver, "Over SSH");

    let tui = SteadTui::new(CWD)
        .with_clipboard(move || Err("there is no display".to_owned()))
        .over_ssh();
    let mut driver = open_with(&steady, tui);
    driver.key(control('v'));
    assert_shows(&driver, "there is no display. Over SSH,");
    assert_app_snapshots!(&mut driver, "clipboard_over_ssh");

    let mut driver = open_with_clipboard(&steady, Ok(Clipped::Empty));
    driver.key(control('v'));
    assert_shows(&driver, "The clipboard has no image or text");
}

#[test]
fn a_paste_of_paths_to_images_and_pdfs_attaches_them_and_undo_gives_the_text_back() {
    let scratch = files();
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open(&steady);
    type_text(&mut driver, "see ");
    let spec = at(&scratch, "My Spec.pdf").replace(' ', "\\ ");
    let pasted = format!("{} {spec} ", at(&scratch, "shot.png"));
    driver.paste(&pasted);
    assert_shows(&driver, "see  \u{f03e} Image 1   \u{f15b} My Spec.pdf ");
    driver.wait_for_response();
    driver.wait_for_response();
    assert_eq!(
        uploads(&steady),
        [upload("shot.png", PNG), upload("My Spec.pdf", PDF)]
    );

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('u'));
    assert_hides(&driver, "Image 1");
    let draft = format!("see {pasted}");
    driver.tick_at(1000);
    // The Draft has the text again, and no files.
    let saved = steady.wait_for_request(
        |body| matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if *text == draft),
    );
    let RequestBody::ThreadSetDraft { attachments, .. } = saved.body else {
        unreachable!();
    };
    assert!(attachments.unwrap_or_default().is_empty());
}

#[test]
fn a_path_among_other_text_or_to_no_image_stays_text() {
    let scratch = files();
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open(&steady);
    let pasted = [
        format!("see {}", at(&scratch, "shot.png")),
        at(&scratch, "notes.txt"),
        at(&scratch, "no.png"),
        at(&scratch, "docs"),
    ];
    for text in &pasted {
        driver.paste(text);
        driver.paste("\n");
    }
    assert_hides(&driver, "Image 1");
    assert!(uploads(&steady).is_empty());
}

#[test]
fn a_file_over_ten_mebibytes_is_refused() {
    let scratch = files();
    let steady = a_steady(CWD, json!({}), &[]);
    let large = Clipped::Image {
        extension: "png",
        bytes: vec![0; 10 * 1024 * 1024 + 1],
    };
    let mut driver = open_with_clipboard(&steady, Ok(large));
    driver.key(control('v'));
    assert_shows(&driver, "The clipboard's image is over 10 MiB");

    driver.paste(&at(&scratch, "large.png"));
    assert_shows(&driver, "large.png is 10.1 MiB");
    assert_hides(&driver, "Image 1");
    assert!(uploads(&steady).is_empty());
}

#[test]
fn deleting_a_chip_removes_the_attachment_from_the_draft() {
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    driver.wait_for_response();
    driver.tick_at(1000);
    driver.wait_for_response();
    driver.key(KeyCode::Backspace);
    driver.tick_at(2000);
    driver.wait_for_response();

    let drafts: Vec<_> = asked(&steady)
        .into_iter()
        .filter_map(|body| match body {
            RequestBody::ThreadSetDraft {
                text, attachments, ..
            } => Some((text, attachments)),
            _ => None,
        })
        .collect();
    let saved = (Some("[Image 1]".to_owned()), Some(refs(&["Image 1.png"])));
    assert_eq!(drafts, [saved, (None, Some(Vec::new()))]);
}

#[test]
fn a_draft_with_files_shows_their_chips() {
    let files = json!([uploaded("Image 1.png", PNG), uploaded("My Spec.pdf", PDF)]);
    let draft = "[Image 1] against [My Spec.pdf]";
    let extra = json!({ "draft": draft, "draft_attachments": files });
    let steady = a_steady(CWD, extra, &[]);
    let mut driver = open(&steady);
    assert_shows(&driver, "\u{f03e} Image 1  against  \u{f15b} My Spec.pdf ");
    assert_hides(&driver, "attached:");
    assert_app_snapshots!(&mut driver, "chips");
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with(draft, &["Image 1.png", "My Spec.pdf"]));
}

#[test]
fn a_message_waits_for_its_files() {
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Still attaching Image 1.png");
    assert_shows(&driver, "Image 1 ");
    driver.wait_for_response();
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with("[Image 1]", &["Image 1.png"]));
}

#[test]
fn a_file_that_steady_refuses_leaves_the_composer() {
    let steady = FakeSteady::new();
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.upsert_index_record("thread", THREAD, record(CWD, json!({})));
    steady.append_thread_log(&ThreadId::new(THREAD), []);
    let error = RequestError {
        code: ErrorCode::AttachmentStoreFailed,
        message: "Steady couldn't store the file".to_owned(),
        details: None,
    };
    steady.respond_with(move |body, _| {
        matches!(body, RequestBody::AttachmentUpload { .. }).then(|| Outcome::Error(error.clone()))
    });
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    driver.wait_for_response();
    assert_shows(
        &driver,
        "Image 1.png isn't attached: Steady couldn't store the file",
    );
    assert_hides(&driver, "\u{f03e}");
}

#[test]
fn at_on_an_image_keeps_the_path_and_attaches_it() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let steady = a_steady(cwd, json!({}), &["shot.png", "My Spec.pdf"]);
    let mut driver = open_with(&steady, SteadTui::new(cwd));
    search(&mut driver, "@shot");
    driver.key(KeyCode::Enter);
    driver.wait_for_response();
    assert_eq!(uploads(&steady), [upload("shot.png", PNG)]);
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with("@shot.png ", &["shot.png"]));
}

#[test]
fn at_on_any_other_file_inserts_only_the_path() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let steady = a_steady(cwd, json!({}), &["My Spec.pdf"]);
    let mut driver = open_with(&steady, SteadTui::new(cwd));
    search(&mut driver, "@Spec");
    driver.key(KeyCode::Tab);
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with("@My Spec.pdf ", &[]));
    assert!(uploads(&steady).is_empty());
}

#[test]
fn a_chip_opens_from_normal_and_with_a_click() {
    let steady = a_steady(CWD, json!({}), &[]);
    steady.respond_with(|body, _| {
        let RequestBody::AttachmentPath { content_ref } = body else {
            return None;
        };
        Some(Outcome::Result(ResponseBody::AttachmentPath {
            path: format!("/steady/{}", content_ref.as_str()),
        }))
    });
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    driver.wait_for_response();

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('g'));
    driver.key(KeyCode::Char('x'));
    driver.wait_for_response();
    click_on(&mut driver, "Image 1");
    driver.wait_for_response();
    let path = PathBuf::from("/steady/ref-Image 1.png");
    assert_eq!(driver.opened_paths(), [path.clone(), path]);
}

#[test]
fn an_answer_to_a_question_takes_paths_as_text() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let extra = json!({ "state": "waiting_on_user" });
    let steady = a_steady(cwd, extra, &["shot.png"]);
    let mut log = Log::new(&steady);
    log.append([user("m1", "Fix the build"), started(), set_turn("m1")]);
    let tui = SteadTui::new(cwd).with_clipboard(clipped_image);
    let mut driver = open_with(&steady, tui);
    let question = json!({
        "type": "question",
        "request_id": "req-1",
        "prompts": [{
            "id": "p1",
            "header": "Screenshot",
            "text": "Which one?",
            "choices": [],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("q1", question)]);
    assert_shows(&driver, "Which one?");

    driver.paste(&at(&scratch, "shot.png"));
    assert_shows(&driver, "shot.png");
    type_text(&mut driver, " ");
    search(&mut driver, "@shot");
    driver.key(KeyCode::Enter);
    driver.key(control('v'));
    assert_shows(&driver, "An answer to a question takes no attachments yet");
    assert_hides(&driver, "\u{f03e}");
    assert!(uploads(&steady).is_empty());
}

/// Opens "Attach file…" from the Command Palette.
fn ask_attach(driver: &mut Driver) {
    click_on(driver, "Command Palette");
    type_text(driver, ">attach file");
    driver.key(KeyCode::Enter);
}

#[test]
fn attach_file_completes_a_path_and_takes_any_type() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let steady = a_steady(cwd, json!({}), &[]);
    let mut driver = open_with(&steady, SteadTui::new(cwd));
    ask_attach(&mut driver);
    assert_shows(&driver, "Attach file");
    assert_shows(&driver, "docs/");
    assert_shows(&driver, "notes.txt");

    // Into a directory, and out of it again.
    type_text(&mut driver, "do");
    driver.key(KeyCode::Tab);
    assert_shows(&driver, "› docs/");
    assert_shows(&driver, "plan.md");
    driver.key(control('u'));
    type_text(&mut driver, "not");
    assert_hides(&driver, "shot.png");
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Attach file");
    assert_shows(&driver, "\u{f15b} notes.txt ");
    driver.wait_for_response();
    assert_eq!(uploads(&steady), [upload("notes.txt", b"notes")]);
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with("[notes.txt]", &["notes.txt"]));
}

#[test]
fn attach_file_says_what_is_wrong_with_a_path() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let steady = a_steady(cwd, json!({}), &[]);
    let mut driver = open_with(&steady, SteadTui::new(cwd));
    ask_attach(&mut driver);
    type_text(&mut driver, "nothing");
    assert_shows(&driver, "No such file");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "There is no file at");

    // A dropped path takes the place of what is typed.
    ask_attach(&mut driver);
    type_text(&mut driver, "no");
    driver.paste(&format!("'{}'", at(&scratch, "My Spec.pdf")));
    driver.key(KeyCode::Enter);
    driver.wait_for_response();
    assert_eq!(uploads(&steady), [upload("My Spec.pdf", PDF)]);
}

#[test]
fn attach_file_lists_what_the_directory_has() {
    let steady = a_steady(CWD, json!({}), &[]);
    let tui = SteadTui::new(CWD).with_file_lister(|directory| {
        assert_eq!(directory, PathBuf::from(CWD));
        let entry = |name: &str, is_dir| PathEntry {
            name: name.to_owned(),
            is_dir,
        };
        Ok(vec![
            entry(".env", false),
            entry("docs", true),
            entry("shot.png", false),
        ])
    });
    let mut driver = open_with(&steady, tui);
    ask_attach(&mut driver);
    assert_hides(&driver, ".env");
    assert_app_snapshots!(&mut driver, "attach_file");
    type_text(&mut driver, ".");
    assert_shows(&driver, ".env");
}

#[test]
fn a_refused_message_comes_back_with_its_chips() {
    let steady = FakeSteady::new();
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.upsert_index_record("thread", THREAD, record(CWD, json!({})));
    steady.append_thread_log(&ThreadId::new(THREAD), []);
    let error = RequestError {
        code: ErrorCode::UnknownThread,
        message: "Not now".to_owned(),
        details: None,
    };
    steady.respond_with(move |body, _| match body {
        RequestBody::AttachmentUpload { name, bytes } => {
            Some(Outcome::Result(ResponseBody::AttachmentUploaded {
                attachment: uploaded(name, bytes),
            }))
        }
        RequestBody::ThreadSend { .. } => Some(Outcome::Error(error.clone())),
        _ => None,
    });
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    driver.wait_for_response();
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Image 1");
    driver.wait_for_response();
    assert_shows(&driver, "\u{f03e} Image 1 ");
    assert_hides(&driver, "attached:");
    // One key takes the chip and its file.
    driver.key(KeyCode::Backspace);
    assert_hides(&driver, "Image 1");
    assert_hides(&driver, "attached:");
}

#[test]
fn a_queued_message_has_chips_to_edit() {
    let steady = a_steady(CWD, json!({}), &[]);
    let files = json!([uploaded("Image 1.png", PNG)]);
    let queue = json!({
        "messages": [{ "id": "q1", "text": "see [Image 1]", "attachments": files }],
    });
    steady.upsert_index_record("thread_queue", THREAD, queue);
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
            .then_some(Outcome::Result(ResponseBody::ThreadQueueEdited))
    });
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_shows(&driver, "see  \u{f03e} Image 1 ");
    driver.key(control('v'));
    driver.wait_for_response();
    driver.key(KeyCode::Enter);
    let edit = steady
        .wait_for_request(|body| matches!(body, RequestBody::ThreadQueueEdit { .. }))
        .body;
    let RequestBody::ThreadQueueEdit {
        text, attachments, ..
    } = edit
    else {
        unreachable!();
    };
    assert_eq!(text, "see [Image 1][Image 2]");
    assert_eq!(attachments, Some(refs(&["Image 1.png", "Image 2.png"])));
}

#[test]
fn an_at_path_that_is_typed_out_attaches_its_image() {
    let scratch = files();
    let cwd = scratch.root.to_str().unwrap();
    let steady = a_steady(cwd, json!({}), &["shot.png"]);
    let mut driver = open_with(&steady, SteadTui::new(cwd));
    search(&mut driver, "@shot.png");
    driver.key(KeyCode::Char(' '));
    driver.wait_for_response();
    assert_eq!(uploads(&steady), [upload("shot.png", PNG)]);
}

#[test]
fn a_chip_that_is_yanked_after_a_send_still_has_its_file() {
    let mut composer = Composer::new(Preset::Emacs);
    let (id, _) = composer.insert_file(&image("a.png"));
    assert!(composer.stored(id, png("a", "a.png")));
    let context = KeyContext {
        width: 60,
        chips: &Chips::default(),
        history: &[],
    };
    let control_key = |composer: &mut Composer, key| {
        composer.handle_key(control(key), &context);
    };
    control_key(&mut composer, 'a');
    control_key(&mut composer, 'k');
    composer.insert("first");
    composer.take();
    control_key(&mut composer, 'y');
    assert_eq!(composer.text(), "[Image 1]");
    assert_eq!(names(&composer.attachments()), ["a.png"]);
}

#[test]
fn a_draft_from_another_device_does_not_take_a_file_that_is_on_its_way() {
    let steady = a_steady(CWD, json!({}), &[]);
    let mut driver = open_with_clipboard(&steady, clipped_image());
    driver.key(control('v'));
    // The text is saved as it is here, and then another Device changes it.
    for (seq, draft) in [(2, "[Image 1]"), (3, "from elsewhere")] {
        driver.client_event(ClientEvent::EnvironmentIndexChange {
            subscription_id: 1,
            cursor: Cursor {
                epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
                seq,
            },
            change: IndexChange::Upsert {
                record: IndexRecord {
                    kind: "thread".to_owned(),
                    key: THREAD.to_owned(),
                    value: record(CWD, json!({ "draft": draft })),
                },
            },
        });
    }
    assert_hides(&driver, "from elsewhere");
    driver.wait_for_response();
    let sent = send(&mut driver, &steady);
    assert_eq!(sent, send_with("[Image 1]", &["Image 1.png"]));
}

#[test]
fn the_edit_of_a_pending_message_stays_open_while_a_file_is_on_its_way() {
    let steady = a_steady(CWD, json!({}), &[]);
    let queue = json!({
        "messages": [
            { "id": "q1", "text": "first", "attachments": [] },
            { "id": "q2", "text": "second", "attachments": [] },
        ],
    });
    steady.upsert_index_record("thread_queue", THREAD, queue);
    let mut driver = open_with_clipboard(&steady, clipped_image());
    let older = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    let newer = KeyEvent::new(KeyCode::Down, KeyModifiers::ALT);
    driver.key(older);
    driver.key(control('v'));
    for key in [older, newer] {
        driver.key(key);
        assert_shows(&driver, "Still attaching Image 1.png");
        assert_shows(&driver, "second \u{f03e} Image 1 ");
    }
    driver.wait_for_response();
    driver.key(older);
    // The edit was saved with the file, as the other one opened.
    let edit = steady
        .wait_for_request(|body| matches!(body, RequestBody::ThreadQueueEdit { .. }))
        .body;
    let RequestBody::ThreadQueueEdit { attachments, .. } = edit else {
        unreachable!();
    };
    assert_eq!(attachments, Some(refs(&["Image 1.png"])));
}
