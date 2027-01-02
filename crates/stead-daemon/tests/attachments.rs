//! Seam 1 tests for Attachments (#481): `attachment_upload`, the size limit, storing the same
//! content once, synced Drafts, the queue, Forks and Rewind, what the agent gets, deleting what
//! nothing uses, and the images that tools return (#483). They go through `stead-client` against a
//! real Steady.

mod common;

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use common::claude::{
    FakeClaude, Follower, on_profile, outcomes, read_complete_stdin_log, says, shape, turns,
};
use common::index;
use common::pi::{FakePi, pi_scenario};
use common::{Home, outcome, wait_for, write_script};
use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, ApprovalSpec, Scenario, SubagentSpec, TurnSpec};
use stead_protocol::request::{
    ErrorCode, FollowUp, MAX_ATTACHMENT_LEN, MAX_MESSAGE_ATTACHMENTS, Outcome, RequestBody,
    ResponseBody, RewindMode,
};
use stead_protocol::thread::THREAD_QUEUE_RECORD_KIND;
use stead_protocol::thread_log::{
    ApprovalOptionId, Attachment, ContentRef, HarnessRequestId, ImageDimensions, Item, ItemId,
    ItemKind, NoticeLevel, StoredAttachment, ThreadId, ToolAttachment,
};

const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        attachment_sweep_tick: Duration::from_millis(10),
        ..home.options()
    }
}

fn start(home: &Home) -> RunningSteady {
    home.start(options(home))
}

/// The start of a PNG that is 3 pixels wide and 2 high, with `mark` to tell it from others.
fn png(mark: u8) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02\x08\x06\0\0\0".to_vec();
    png.push(mark);
    png
}

/// A valid 3×2 PNG whose red channel is `mark` to tell it from others.
fn valid_png(mark: u8) -> Vec<u8> {
    encode_rgba(
        &RgbaImage::from_pixel(3, 2, Rgba([mark, 40, 80, 255])),
        ImageFormat::Png,
    )
}

fn encode_rgba(img: &RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format).unwrap();
    out
}

/// Inserts an APP1 EXIF segment carrying `orientation` after the JPEG SOI marker.
fn jpeg_with_orientation(img: &RgbImage, orientation: u16) -> Vec<u8> {
    let mut raw = Vec::new();
    img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Jpeg)
        .unwrap();
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&0x002A_u16.to_le_bytes());
    tiff.extend_from_slice(&8_u32.to_le_bytes());
    tiff.extend_from_slice(&1_u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112_u16.to_le_bytes());
    tiff.extend_from_slice(&3_u16.to_le_bytes());
    tiff.extend_from_slice(&1_u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&[0, 0]);
    tiff.extend_from_slice(&0_u32.to_le_bytes());
    let payload_len = 2 + 6 + tiff.len();
    let mut out = Vec::with_capacity(raw.len() + payload_len + 2);
    out.extend_from_slice(&raw[..2]);
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&(u16::try_from(payload_len).unwrap()).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&raw[2..]);
    out
}

fn decode_claude_image(block: &Value) -> (String, Vec<u8>) {
    assert_eq!(block["type"], "image");
    let media_type = block["source"]["media_type"].as_str().unwrap().to_owned();
    let bytes = BASE64_STANDARD
        .decode(block["source"]["data"].as_str().unwrap())
        .unwrap();
    (media_type, bytes)
}

fn notices_of(items: &[Item]) -> Vec<(NoticeLevel, String)> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Notice { level, text } => Some((*level, text.clone())),
            _ => None,
        })
        .collect()
}

fn ask(client: &Client, body: RequestBody) -> Result<ResponseBody, ErrorCode> {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => Ok(result),
        Outcome::Error(error) => Err(error.code),
    }
}

fn try_upload(client: &Client, name: &str, bytes: &[u8]) -> Result<StoredAttachment, ErrorCode> {
    let body = RequestBody::AttachmentUpload {
        name: name.to_owned(),
        bytes: bytes.to_vec(),
    };
    match ask(client, body)? {
        ResponseBody::AttachmentUploaded { attachment } => Ok(attachment),
        other => panic!("not an uploaded file: {other:?}"),
    }
}

fn upload(client: &Client, name: &str, bytes: &[u8]) -> StoredAttachment {
    try_upload(client, name, bytes).unwrap()
}

fn path_of(client: &Client, attachment: &StoredAttachment) -> Result<PathBuf, ErrorCode> {
    let content_ref = attachment.content_ref.clone();
    match ask(client, RequestBody::AttachmentPath { content_ref })? {
        ResponseBody::AttachmentPath { path } => Ok(path.into()),
        other => panic!("not a path: {other:?}"),
    }
}

fn refs(attachments: &[&StoredAttachment]) -> Vec<ContentRef> {
    let refs = attachments.iter().map(|it| it.content_ref.clone());
    refs.collect()
}

fn try_send(
    thread: &Follower,
    text: &str,
    follow_up: Option<FollowUp>,
    attachments: Vec<ContentRef>,
) -> Result<ItemId, ErrorCode> {
    let body = RequestBody::ThreadSend {
        thread_id: thread.thread_id.clone(),
        text: text.to_owned(),
        follow_up,
        attachments,
    };
    match ask(&thread.client, body)? {
        ResponseBody::ThreadSent { item_id, .. } => Ok(item_id),
        other => panic!("not a sent message: {other:?}"),
    }
}

fn send(thread: &Follower, text: &str, attachments: &[&StoredAttachment]) -> ItemId {
    try_send(thread, text, None, refs(attachments)).unwrap()
}

fn set_draft(
    client: &Client,
    thread_id: &ThreadId,
    text: &str,
    attachments: Option<Vec<ContentRef>>,
) -> Result<ResponseBody, ErrorCode> {
    let body = RequestBody::ThreadSetDraft {
        thread_id: thread_id.clone(),
        text: Some(text.to_owned()),
        attachments,
    };
    ask(client, body)
}

fn delete(client: &Client, thread_id: &ThreadId) {
    let body = RequestBody::ThreadDelete {
        thread_id: thread_id.clone(),
        remove_worktree: false,
    };
    assert_eq!(ask(client, body), Ok(ResponseBody::ThreadDeleted));
}

/// The files that the log has for the message with this text.
fn files_of(items: &[Item], message: &str) -> Vec<Attachment> {
    let mut found = items.iter().filter_map(|item| match &item.kind {
        ItemKind::UserMessage {
            text, attachments, ..
        } if text == message => Some(attachments.clone()),
        _ => None,
    });
    found.next().expect("the message is in the log")
}

/// Waits until the record of this kind that belongs to the Thread passes `done`.
fn wait_for_record(
    client: &Client,
    kind: &str,
    thread_id: &ThreadId,
    done: impl Fn(&Value) -> bool,
) {
    let index = client.subscribe_environment_index();
    wait_for("the record", || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(index)?;
        let record = records.get(kind, thread_id.as_str())?;
        done(record).then_some(())
    });
}

/// Waits until the Draft in the Thread's Environment index record passes `done`.
#[track_caller]
fn wait_for_draft(
    client: &Client,
    thread_id: &ThreadId,
    what: &str,
    done: impl Fn(&Value) -> bool,
) {
    let index = client.subscribe_environment_index();
    index::wait_for_thread_record(client, index, thread_id, what, |record| {
        done(record).then_some(())
    });
}

/// The files in Steady's store.
fn stored(home: &Home) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(home.paths().data.join("attachments")) else {
        return Vec::new();
    };
    entries.map(|entry| entry.unwrap().path()).collect()
}

/// The content blocks of the last message that a fake Claude was sent.
fn claude_was_sent(home: &Home) -> Vec<Value> {
    let log = read_complete_stdin_log(&home.root().join("fake/stdin.jsonl")).unwrap();
    let mut messages = log.iter().filter(|entry| entry.prompt_text.is_some());
    let content = &messages.next_back().unwrap().raw["message"]["content"];
    content.as_array().expect("it has blocks").clone()
}

fn mention(path: &Path) -> String {
    format!("@\"{}\"", path.display())
}

#[test]
fn uploading_describes_the_file_and_a_client_can_find_it() {
    let home = Home::new();
    let _steady = start(&home);
    let (client, _) = home.connect();

    let shot = upload(&client, "shot.png", &png(1));
    assert_eq!(
        shot,
        StoredAttachment {
            content_ref: shot.content_ref.clone(),
            name: "shot.png".to_owned(),
            media_type: "image/png".to_owned(),
            size: 30,
            dimensions: Some(ImageDimensions {
                width: 3,
                height: 2
            }),
        }
    );
    let path = path_of(&client, &shot).unwrap();
    assert_eq!(path.extension().unwrap(), "png");
    assert_eq!(fs::read(&path).unwrap(), png(1));
    // An agent that gets the path mustn't change what other messages have too.
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o400
    );

    let notes = upload(&client, "notes.md", b"# Notes");
    assert_eq!(
        (notes.media_type.as_str(), notes.dimensions),
        ("text/plain", None)
    );

    let unknown = StoredAttachment {
        content_ref: ContentRef::new("nothing"),
        ..notes
    };
    assert_eq!(
        path_of(&client, &unknown),
        Err(ErrorCode::UnknownAttachment)
    );
}

#[test]
fn a_file_of_10_mib_is_stored_and_a_larger_one_is_refused() {
    let home = Home::new();
    let _steady = start(&home);
    let (client, _) = home.connect();

    let mut bytes = vec![7; MAX_ATTACHMENT_LEN + 1];
    assert_eq!(
        try_upload(&client, "big.bin", &bytes),
        Err(ErrorCode::AttachmentTooLarge)
    );
    // One that fits in no frame gets the same answer.
    assert_eq!(
        try_upload(&client, "huge.bin", &vec![7; 13 * 1024 * 1024]),
        Err(ErrorCode::AttachmentTooLarge)
    );
    assert!(stored(&home).is_empty());

    bytes.pop();
    let largest = upload(&client, "big.bin", &bytes);
    assert_eq!(largest.size, 10 * 1024 * 1024);
    let path = path_of(&client, &largest).unwrap();
    assert!(fs::read(path).unwrap() == bytes);
}

#[test]
fn a_name_that_no_file_can_have_is_refused() {
    let home = Home::new();
    let _steady = start(&home);
    let (client, _) = home.connect();
    for name in ["", "  ", "..", "a/b.txt", "a\nb", &"a".repeat(256)] {
        assert_eq!(
            try_upload(&client, name, b"hi"),
            Err(ErrorCode::InvalidAttachment),
            "{name:?}"
        );
    }
    assert!(stored(&home).is_empty());
}

#[test]
fn the_same_content_is_stored_once_whatever_it_is_called() {
    let home = Home::new();
    let steady = start(&home);
    let (client, _) = home.connect();
    let first = upload(&client, "a.txt", b"same");
    assert_eq!(upload(&client, "a.txt", b"same"), first);
    drop(client);
    drop(steady);

    let _steady = start(&home);
    let (client, _) = home.connect();
    let renamed = upload(&client, "b.txt", b"same");
    assert_eq!(renamed.name, "b.txt");
    assert_ne!(renamed.content_ref, first.content_ref);
    assert_eq!(path_of(&client, &renamed), path_of(&client, &first));
    assert_eq!(stored(&home).len(), 1);

    // A file that went missing is there again after another upload.
    fs::remove_file(path_of(&client, &first).unwrap()).unwrap();
    assert_eq!(upload(&client, "a.txt", b"same"), first);
    assert_eq!(
        fs::read(path_of(&client, &first).unwrap()).unwrap(),
        b"same"
    );
}

#[test]
fn the_agent_gets_the_text_as_typed_and_then_the_files_in_order() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen", "Seen again"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot_bytes = valid_png(1);
    let shot = upload(&thread.client, "Image 1", &shot_bytes);
    let report = upload(&thread.client, "report.pdf", b"%PDF-1.7");
    let log = upload(&thread.client, "build.log", b"it failed");

    let text = "See [build.log], [Image 1]\nand [report.pdf].";
    send(&thread, text, &[&log, &shot, &report]);
    let items = thread.wait_for_turns(1);

    let files = [&log, &shot, &report].map(|it| Attachment::Content(it.clone()));
    assert_eq!(files_of(&items, text), files);
    let native = |kind: &str, media_type: &str, bytes: &[u8]| {
        let data = BASE64_STANDARD.encode(bytes);
        json!({
            "type": kind,
            "source": { "type": "base64", "media_type": media_type, "data": data },
        })
    };
    let log_path = path_of(&thread.client, &log).unwrap();
    assert_eq!(
        claude_was_sent(&home),
        [
            json!({ "type": "text", "text": text }),
            // Claude takes no such file, so it gets the path.
            json!({ "type": "text", "text": mention(&log_path) }),
            native("image", "image/png", &shot_bytes),
            native("document", "application/pdf", b"%PDF-1.7"),
        ]
    );

    // The same file twice stays two files.
    send(&thread, "[Image 1] [Image 2]", &[&shot, &shot]);
    thread.wait_for_turns(2);
    assert_eq!(claude_was_sent(&home).len(), 3);
}

/// How long [`files_that_do_not_fit_in_one_message_are_sent_as_paths`] waits for its Turn.
/// Sending two 7 MiB files through the fake harness can exceed [`common::PATIENCE`] (25 s) under
/// load; staying below nextest's 120 s limit lets a stuck wait fail with its own message.
const LARGE_ATTACHMENT_PATIENCE: Duration = Duration::from_secs(90);

/// Like [`Follower::wait_for_turns`], but waits up to `patience` instead of [`common::PATIENCE`].
/// Kept local to this binary so unrelated integration tests are not pulled into `check:stress`.
fn wait_for_turns_within(thread: &Follower, count: usize, patience: Duration) {
    let deadline = Instant::now() + patience;
    loop {
        let items = thread.items();
        if outcomes(&items).len() == count {
            return;
        }
        let left = deadline.checked_duration_since(Instant::now());
        if left.is_none_or(|left| thread.client.events().recv_timeout(left).is_err()) {
            panic!("the end of the Turn never came: {:#?}", shape(&items));
        }
    }
}

#[test]
fn files_that_do_not_fit_in_one_message_are_sent_as_paths() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let pdf = |mark: u8| {
        let mut pdf = b"%PDF-1.7".to_vec();
        pdf.resize(7 * 1024 * 1024, mark);
        pdf
    };
    let (first, second) = (
        upload(&thread.client, "a.pdf", &pdf(1)),
        upload(&thread.client, "b.pdf", &pdf(2)),
    );
    send(&thread, "[a.pdf] [b.pdf]", &[&first, &second]);
    wait_for_turns_within(&thread, 1, LARGE_ATTACHMENT_PATIENCE);
    let sent = claude_was_sent(&home);
    assert_eq!(sent[1]["type"], "document");
    let path = path_of(&thread.client, &second).unwrap();
    assert_eq!(sent[2], json!({ "type": "text", "text": mention(&path) }));
}

#[test]
fn a_model_that_takes_no_images_gets_the_path_and_one_that_does_gets_the_image() {
    for takes_images in [true, false] {
        let home = Home::new();
        let mut scenario = pi_scenario(&["Seen"]);
        if !takes_images {
            scenario.pi.input_modalities = vec!["text".to_owned()];
        }
        FakePi::install(&home, &scenario);
        let _steady = start(&home);
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
        let shot_bytes = valid_png(1);
        let shot = upload(&thread.client, "Image 1", &shot_bytes);
        let report = upload(&thread.client, "report.pdf", b"%PDF-1.7");
        send(&thread, "[Image 1] [report.pdf]", &[&shot, &report]);
        thread.wait_for_turns(1);

        let log = read_complete_stdin_log(&home.root().join("fake-pi/stdin.jsonl")).unwrap();
        let mut prompts = log.iter().filter(|entry| entry.raw["type"] == "prompt");
        let prompt = &prompts.next().unwrap().raw;
        let report = mention(&path_of(&thread.client, &report).unwrap());
        if takes_images {
            assert_eq!(
                prompt["message"],
                format!("[Image 1] [report.pdf]\n{report}")
            );
            let data = BASE64_STANDARD.encode(&shot_bytes);
            let image = json!({ "type": "image", "data": data, "mimeType": "image/png" });
            assert_eq!(prompt["images"], json!([image]));
        } else {
            let shot = mention(&path_of(&thread.client, &shot).unwrap());
            assert_eq!(
                prompt["message"],
                format!("[Image 1] [report.pdf]\n{shot}\n{report}")
            );
            assert_eq!(prompt.get("images"), None);
        }
    }
}

/// The first message is there before the agent has said what it takes.
#[test]
fn an_acp_agent_gets_an_image_in_its_first_message_only_if_it_takes_images() {
    for takes_images in [true, false] {
        let home = Home::new();
        let mut scenario = Scenario::acp_v1().with_turn(says("Seen"));
        scenario.acp.supports_image = takes_images;
        let scenario_file = home.root().join("scenario.json");
        scenario.write_to_file(&scenario_file).unwrap();
        let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
        let (agent, log) = (home.root().join("agent"), home.root().join("stdin.jsonl"));
        write_script(
            &agent,
            &format!(
                r#"sleep 0.5
exec "{}" --scenario "{}" --stdin-log "{}" "$@""#,
                steady.with_file_name("stead-fake-harness").display(),
                scenario_file.display(),
                log.display(),
            ),
        );
        home.configure(&format!(
            "[profiles.agent]\nharness = \"acp\"\nbinary_path = \"{}\"\n",
            agent.display()
        ));
        let _steady = start(&home);
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));
        let shot_bytes = valid_png(1);
        let shot = upload(&thread.client, "Image 1", &shot_bytes);
        send(&thread, "[Image 1]", &[&shot]);
        thread.wait_for_turns(1);

        let log = read_complete_stdin_log(&log).unwrap();
        let mut prompts = log
            .iter()
            .filter(|entry| entry.raw["method"] == "session/prompt");
        let sent = &prompts.next().unwrap().raw["params"]["prompt"];
        assert_eq!(sent[0], json!({ "type": "text", "text": "[Image 1]" }));
        if takes_images {
            let data = BASE64_STANDARD.encode(&shot_bytes);
            let image = json!({ "type": "image", "data": data, "mimeType": "image/png" });
            assert_eq!(sent[1], image);
        } else {
            let path = path_of(&thread.client, &shot).unwrap();
            assert_eq!(sent[1]["type"], "resource_link");
            assert_eq!(sent[1]["uri"], format!("file://{}", path.display()));
        }
    }
}

#[test]
fn a_draft_syncs_its_files_to_every_device_and_keeps_them_over_a_restart() {
    let home = Home::new();
    let steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &png(1));
    let id = thread.thread_id.clone();
    let set = set_draft(&thread.client, &id, "See [Image 1]", Some(refs(&[&shot])));
    assert_eq!(set, Ok(ResponseBody::ThreadDraftSet));
    let has_draft = |record: &Value| {
        record["draft"] == "See [Image 1]" && record["draft_attachments"] == json!([shot])
    };
    let (other, _) = home.connect();
    wait_for_draft(&other, &id, "the Draft with its file", has_draft);

    // A refused one changes nothing.
    let unknown = vec![ContentRef::new("nothing")];
    assert_eq!(
        set_draft(&other, &id, "New", Some(unknown.clone())),
        Err(ErrorCode::UnknownAttachment)
    );
    let too_many = vec![shot.content_ref.clone(); MAX_MESSAGE_ATTACHMENTS + 1];
    assert_eq!(
        set_draft(&other, &id, "New", Some(too_many)),
        Err(ErrorCode::InvalidAttachment)
    );
    assert_eq!(
        try_send(&thread, "Hi", None, unknown),
        Err(ErrorCode::UnknownAttachment)
    );
    drop(other);
    let unused = upload(&thread.client, "unused.txt", b"unused");
    let unused = path_of(&thread.client, &unused).unwrap();
    let id = thread.stop_with(steady);

    home.advance_clock(3 * DAY);
    let _steady = start(&home);
    let (client, _) = home.connect();
    wait_for_draft(
        &client,
        &id,
        "the Draft with its file, after the restart",
        has_draft,
    );
    wait_for("the end of the unused file", || {
        (!unused.exists()).then_some(())
    });
    assert!(path_of(&client, &shot).unwrap().is_file());

    // A client that only knows the text keeps the files, until it clears the Draft.
    set_draft(&client, &id, "Look at [Image 1]", None).unwrap();
    wait_for_draft(&client, &id, "the new text with the file kept", |record| {
        record["draft"] == "Look at [Image 1]" && record["draft_attachments"] == json!([shot])
    });
    let cleared = set_draft(&client, &id, "", None);
    assert_eq!(cleared, Ok(ResponseBody::ThreadDraftSet));
    wait_for_draft(&client, &id, "no Draft", |record| {
        record.get("draft").is_none() && record.get("draft_attachments").is_none()
    });
}

/// A Turn that goes on until its approval request is answered.
fn held_turn() -> TurnSpec {
    TurnSpec::new()
        .with_action(Action::Approval(ApprovalSpec {
            request_id: Some("hold".to_owned()),
            tool_use_id: "toolu_hold".to_owned(),
            tool_name: "Bash".to_owned(),
            title: Some("Run ls".to_owned()),
            decision_reason: None,
            input: json!({ "command": "ls" }),
            permission_suggestions: Vec::new(),
            suppress_always_allow_rule: true,
            auto_mode_unchecked: false,
            options: Vec::new(),
            timeout_ms: Some(30_000),
        }))
        .with_action(Action::text(["Done"]))
}

/// The option of the approval request, once there is one.
fn wait_for_approval(thread: &Follower) -> ApprovalOptionId {
    let option = |items: &[Item]| {
        items.iter().find_map(|item| match &item.kind {
            ItemKind::ApprovalRequest { options, .. } => Some(options[0].id.clone()),
            _ => None,
        })
    };
    let items = thread.wait_until("the approval request", |items| option(items).is_some());
    option(&items).unwrap()
}

#[test]
fn a_queued_message_keeps_its_files_until_it_goes_out() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(held_turn());
    FakeClaude::install(&home, &scenario.with_turn(says("Seen")));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &valid_png(1));
    let other = upload(&thread.client, "Image 2", &valid_png(2));
    thread.send("Start");
    let option_id = wait_for_approval(&thread);
    let queued = try_send(&thread, "[Image 1]", Some(FollowUp::Queue), refs(&[&shot])).unwrap();
    let edit = |text: &str, attachments| {
        let body = RequestBody::ThreadQueueEdit {
            thread_id: thread.thread_id.clone(),
            item_id: queued.clone(),
            text: text.to_owned(),
            attachments,
        };
        assert_eq!(
            ask(&thread.client, body),
            Ok(ResponseBody::ThreadQueueEdited)
        );
    };
    let wait_for_queue = |text: &str, file: &StoredAttachment| {
        let expected = json!([{ "id": queued, "text": text, "attachments": [file] }]);
        let (client, _) = home.connect();
        wait_for_record(&client, THREAD_QUEUE_RECORD_KIND, &thread.thread_id, |it| {
            it["messages"] == expected
        });
    };
    // Changing only the text leaves the files.
    edit("Look: [Image 1]", None);
    wait_for_queue("Look: [Image 1]", &shot);
    edit("Look: [Image 2]", Some(refs(&[&other])));
    wait_for_queue("Look: [Image 2]", &other);
    // The one that the queue has no more goes, and the one it has stays.
    let (shot, waiting) = (
        path_of(&thread.client, &shot).unwrap(),
        path_of(&thread.client, &other).unwrap(),
    );
    home.advance_clock(DAY);
    wait_for("the end of the first file", || {
        (!shot.exists()).then_some(())
    });
    assert!(waiting.is_file());

    let approve = RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new("hold"),
        option_id,
        message: None,
    };
    ask(&thread.client, approve).unwrap();
    let items = thread.wait_for_turns(2);
    assert_eq!(
        files_of(&items, "Look: [Image 2]"),
        [Attachment::Content(other)]
    );
    assert_eq!(claude_was_sent(&home)[1]["type"], "image");
}

#[test]
fn a_message_that_stop_takes_back_keeps_its_files() {
    let home = Home::new();
    FakeClaude::install(&home, &Scenario::claude().with_turn(held_turn()));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &valid_png(1));
    thread.send("Start");
    wait_for_approval(&thread);
    let steer = refs(&[&shot]);
    try_send(&thread, "[Image 1]", Some(FollowUp::Steer), steer).unwrap();
    let stop = RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    };
    ask(&thread.client, stop).unwrap();
    let (client, _) = home.connect();
    wait_for_record(&client, THREAD_QUEUE_RECORD_KIND, &thread.thread_id, |it| {
        it["messages"][0]["text"] == "[Image 1]"
            && it["messages"][0]["attachments"] == json!([shot])
    });
}

#[test]
fn a_steer_and_a_message_that_interrupts_carry_their_files() {
    let home = Home::new();
    let steered = held_turn().with_action(Action::ConsumeSteers);
    let scenario = Scenario::claude().with_turn(steered);
    let scenario = scenario.with_turn(held_turn()).with_turn(says("Seen"));
    FakeClaude::install(&home, &scenario);
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &valid_png(1));
    thread.send("Start");
    wait_for_approval(&thread);
    let steer = refs(&[&shot]);
    try_send(&thread, "Steer [Image 1]", Some(FollowUp::Steer), steer).unwrap();
    wait_for("the steer", || {
        let sent = claude_was_sent(&home);
        (sent[0]["text"] == "Steer [Image 1]").then_some(())
    });
    assert_eq!(claude_was_sent(&home)[1]["type"], "image");

    let instead = RequestBody::ThreadInterruptAndSend {
        thread_id: thread.thread_id.clone(),
        text: "Instead [Image 1]".to_owned(),
        attachments: refs(&[&shot]),
    };
    ask(&thread.client, instead).unwrap();
    wait_for("the message", || {
        let sent = claude_was_sent(&home);
        (sent[0]["text"] == "Instead [Image 1]").then_some(())
    });
    assert_eq!(claude_was_sent(&home)[1]["type"], "image");
    let kept = [Attachment::Content(shot)];
    let items = thread.items();
    assert_eq!(files_of(&items, "Steer [Image 1]"), kept);
}

#[test]
fn a_handoff_tells_the_next_agent_where_the_files_are() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen"]));
    let pi = FakePi::install(&home, &pi_scenario(&["Hello"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &png(1));
    send(&thread, "[Image 1]", &[&shot]);
    thread.wait_for_turns(1);

    thread.set(on_profile("pi"));
    thread.send("Go on");
    thread.wait_for_turns(2);
    let path = path_of(&thread.client, &shot).unwrap();
    let told = format!("[Image 1]\nAttached: {}", path.display());
    let prompts = pi.prompts();
    assert!(prompts[0].contains(&told), "{prompts:?}");
}

#[test]
fn a_fork_and_a_rewind_keep_the_files() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen", "Done"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let shot = upload(&thread.client, "Image 1", &png(1));
    let kept = [Attachment::Content(shot.clone())];
    let first = send(&thread, "[Image 1]", &[&shot]);
    thread.wait_for_turns(1);

    let fork = thread.fork(first.clone(), None);
    let fork = Follower::follow(home.connect().0, fork.id);
    let items = fork.wait_until("the copied message", |items| {
        items
            .iter()
            .any(|it| matches!(it.kind, ItemKind::UserMessage { .. }))
    });
    assert_eq!(files_of(&items, "[Image 1]"), kept);

    let rewind = RequestBody::ThreadRewind {
        thread_id: thread.thread_id.clone(),
        target_item_id: first,
        mode: RewindMode::ConversationOnly,
    };
    ask(&thread.client, rewind).unwrap();
    let items = thread.wait_until("the Rewind", |items| {
        items
            .iter()
            .any(|it| matches!(it.kind, ItemKind::Rewind { .. }))
    });
    assert_eq!(files_of(&items, "[Image 1]"), kept);

    // The file goes a day after the last of the two Threads that have it.
    delete(&thread.client, &thread.thread_id);
    home.advance_clock(2 * DAY);
    let path = path_of(&fork.client, &shot).unwrap();
    assert!(path.is_file());
    delete(&fork.client, &fork.thread_id);
    home.advance_clock(23 * HOUR);
    std::thread::sleep(Duration::from_millis(100));
    assert!(path.is_file());
    home.advance_clock(HOUR);
    wait_for("the end of the file", || (!path.exists()).then_some(()));
    assert_eq!(
        path_of(&fork.client, &shot),
        Err(ErrorCode::UnknownAttachment)
    );
}

#[test]
fn a_file_goes_a_day_after_the_draft_that_had_it() {
    let home = Home::new();
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let (client, id) = (&thread.client, &thread.thread_id);
    let shot = upload(client, "Image 1", &png(1));
    let renamed = upload(client, "same.png", &png(1));
    let path = path_of(client, &shot).unwrap();
    set_draft(client, id, "[Image 1]", Some(refs(&[&shot]))).unwrap();

    // The other name was never used. The file stays for the first.
    home.advance_clock(DAY);
    wait_for("the end of the unused name", || {
        path_of(client, &renamed).is_err().then_some(())
    });
    assert!(path.is_file());

    set_draft(client, id, "Never mind", Some(Vec::new())).unwrap();
    home.advance_clock(23 * HOUR);
    // Another upload counts as new.
    assert_eq!(upload(client, "Image 1", &png(1)), shot);
    home.advance_clock(23 * HOUR);
    std::thread::sleep(Duration::from_millis(100));
    assert!(path.is_file());
    home.advance_clock(HOUR);
    wait_for("the end of the file", || (!path.exists()).then_some(()));
}

#[test]
fn a_file_that_came_due_while_steady_was_away_goes_when_it_starts() {
    let home = Home::new();
    let steady = start(&home);
    let (client, _) = home.connect();
    let old = upload(&client, "old.txt", b"old");
    home.advance_clock(12 * HOUR);
    let new = upload(&client, "new.txt", b"new");
    let (old_path, new_path) = (
        path_of(&client, &old).unwrap(),
        path_of(&client, &new).unwrap(),
    );
    drop(client);
    drop(steady);
    // As a crash between writing a file and recording it leaves.
    let unrecorded = home.paths().data.join("attachments").join("unfinished");
    fs::write(&unrecorded, "half").unwrap();

    home.advance_clock(12 * HOUR);
    let _steady = start(&home);
    wait_for("the end of the old file", || {
        (!old_path.exists() && !unrecorded.exists()).then_some(())
    });
    assert!(new_path.is_file());
    let (client, _) = home.connect();
    assert_eq!(path_of(&client, &old), Err(ErrorCode::UnknownAttachment));
    home.advance_clock(12 * HOUR);
    wait_for("the end of the new file", || {
        (!new_path.exists()).then_some(())
    });
}

#[test]
fn large_images_and_tiff_or_bmp_are_shrunk_and_converted_without_changing_the_original() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);

    let wide_bytes = encode_rgba(
        &RgbaImage::from_pixel(2400, 1200, Rgba([20, 80, 160, 255])),
        ImageFormat::Png,
    );
    let bmp_bytes = encode_rgba(
        &RgbaImage::from_pixel(12, 8, Rgba([180, 40, 60, 255])),
        ImageFormat::Bmp,
    );
    let tiff_bytes = encode_rgba(
        &RgbaImage::from_pixel(10, 6, Rgba([40, 160, 90, 255])),
        ImageFormat::Tiff,
    );
    let oriented_bytes = jpeg_with_orientation(&RgbImage::from_pixel(16, 8, Rgb([200, 0, 0])), 6);

    let wide = upload(&thread.client, "wide.png", &wide_bytes);
    let bmp = upload(&thread.client, "pic.bmp", &bmp_bytes);
    let tiff = upload(&thread.client, "scan.tiff", &tiff_bytes);
    let oriented = upload(&thread.client, "rotated.jpg", &oriented_bytes);
    send(&thread, "Inspect", &[&wide, &bmp, &tiff, &oriented]);
    let items = thread.wait_for_turns(1);
    assert!(notices_of(&items).is_empty(), "{:?}", notices_of(&items));

    let sent = claude_was_sent(&home);
    assert_eq!(sent.len(), 5);

    let (media_type, bytes) = decode_claude_image(&sent[1]);
    assert_eq!(media_type, "image/png");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (2048, 1024));

    let (media_type, bytes) = decode_claude_image(&sent[2]);
    assert_eq!(media_type, "image/png");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (12, 8));

    let (media_type, bytes) = decode_claude_image(&sent[3]);
    assert_eq!(media_type, "image/png");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (10, 6));

    let (media_type, bytes) = decode_claude_image(&sent[4]);
    assert_eq!(media_type, "image/jpeg");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (8, 16));

    // Originals remain intact and no second Attachment is stored.
    assert_eq!(stored(&home).len(), 4);
    assert_eq!(
        fs::read(path_of(&thread.client, &wide).unwrap()).unwrap(),
        wide_bytes
    );
    assert_eq!(
        fs::read(path_of(&thread.client, &bmp).unwrap()).unwrap(),
        bmp_bytes
    );
    assert_eq!(
        fs::read(path_of(&thread.client, &tiff).unwrap()).unwrap(),
        tiff_bytes
    );
    assert_eq!(
        fs::read(path_of(&thread.client, &oriented).unwrap()).unwrap(),
        oriented_bytes
    );
}

#[test]
fn a_large_bmp_that_exceeds_message_room_before_shrinking_is_still_sent_natively() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);

    let mut pdf_bytes = b"%PDF-1.7".to_vec();
    pdf_bytes.resize(7 * 1024 * 1024, 1);
    // 1600×1400 24-bit BMP is ~6.72 MB raw (~8.96 MB base64), which with the 7 MiB PDF exceeds the
    // 15.5 MiB frame budget before shrinking, but compresses to a few KB PNG after.
    let bmp_bytes = {
        let mut out = Vec::new();
        RgbImage::from_pixel(1600, 1400, Rgb([10, 120, 220]))
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Bmp)
            .unwrap();
        out
    };
    assert!(bmp_bytes.len() > 6 * 1024 * 1024);

    let pdf = upload(&thread.client, "a.pdf", &pdf_bytes);
    let bmp = upload(&thread.client, "big.bmp", &bmp_bytes);
    send(&thread, "[a.pdf] [big.bmp]", &[&pdf, &bmp]);
    wait_for_turns_within(&thread, 1, LARGE_ATTACHMENT_PATIENCE);

    let sent = claude_was_sent(&home);
    assert_eq!(sent[1]["type"], "document");
    let (media_type, bytes) = decode_claude_image(&sent[2]);
    assert_eq!(media_type, "image/png");
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (1600, 1400));
}

#[test]
fn tiff_and_bmp_follow_each_harness_image_support() {
    let tiff_bytes = encode_rgba(
        &RgbaImage::from_pixel(8, 6, Rgba([40, 120, 200, 255])),
        ImageFormat::Tiff,
    );
    let bmp_bytes = encode_rgba(
        &RgbaImage::from_pixel(8, 6, Rgba([200, 120, 40, 255])),
        ImageFormat::Bmp,
    );
    for takes_images in [true, false] {
        let home = Home::new();
        let mut scenario = pi_scenario(&["Seen"]);
        if !takes_images {
            scenario.pi.input_modalities = vec!["text".to_owned()];
        }
        FakePi::install(&home, &scenario);
        let _steady = start(&home);
        let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
        let tiff = upload(&thread.client, "a.tiff", &tiff_bytes);
        let bmp = upload(&thread.client, "b.bmp", &bmp_bytes);
        send(&thread, "[a.tiff] [b.bmp]", &[&tiff, &bmp]);
        let items = thread.wait_for_turns(1);
        assert!(notices_of(&items).is_empty(), "{:?}", notices_of(&items));

        let log = read_complete_stdin_log(&home.root().join("fake-pi/stdin.jsonl")).unwrap();
        let mut prompts = log.iter().filter(|entry| entry.raw["type"] == "prompt");
        let prompt = &prompts.next().unwrap().raw;
        if takes_images {
            assert_eq!(prompt["message"], "[a.tiff] [b.bmp]");
            let images = prompt["images"].as_array().unwrap();
            assert_eq!(images.len(), 2);
            assert_eq!(images[0]["mimeType"], "image/png");
            assert_eq!(images[1]["mimeType"], "image/png");
        } else {
            let tiff_path = mention(&path_of(&thread.client, &tiff).unwrap());
            let bmp_path = mention(&path_of(&thread.client, &bmp).unwrap());
            assert_eq!(
                prompt["message"],
                format!("[a.tiff] [b.bmp]\n{tiff_path}\n{bmp_path}")
            );
            assert_eq!(prompt.get("images"), None);
        }
    }
}

#[test]
fn a_corrupt_image_is_sent_as_its_path_with_a_notice() {
    let home = Home::new();
    FakeClaude::install(&home, &turns(&["Seen"]));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    let broken = upload(&thread.client, "broken.png", &png(1));
    send(&thread, "[broken.png]", &[&broken]);
    let items = thread.wait_for_turns(1);

    let path = path_of(&thread.client, &broken).unwrap();
    assert_eq!(
        claude_was_sent(&home),
        [
            json!({ "type": "text", "text": "[broken.png]" }),
            json!({ "type": "text", "text": mention(&path) }),
        ]
    );
    let notices = notices_of(&items);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, NoticeLevel::Warning);
    assert!(notices[0].1.contains("decode"), "{notices:?}");

    // A model that takes no images gets the original path with no decode notice.
    let home = Home::new();
    let mut scenario = pi_scenario(&["Seen"]);
    scenario.pi.input_modalities = vec!["text".to_owned()];
    FakePi::install(&home, &scenario);
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    let broken = upload(&thread.client, "broken.png", &png(1));
    send(&thread, "[broken.png]", &[&broken]);
    let items = thread.wait_for_turns(1);
    assert!(notices_of(&items).is_empty(), "{:?}", notices_of(&items));
    let path = mention(&path_of(&thread.client, &broken).unwrap());
    let log = read_complete_stdin_log(&home.root().join("fake-pi/stdin.jsonl")).unwrap();
    let prompt = &log
        .iter()
        .find(|entry| entry.raw["type"] == "prompt")
        .unwrap()
        .raw;
    assert_eq!(prompt["message"], format!("[broken.png]\n{path}"));
    assert_eq!(prompt.get("images"), None);
}

#[test]
fn avif_and_heic_are_sent_as_paths_with_a_notice_to_image_harnesses_and_without_to_others() {
    let cases = [
        (
            "photo.avif",
            "image/avif",
            b"\x00\x00\x00\x10ftypavif\x00\x00\x00\x00".as_slice(),
        ),
        (
            "photo.heic",
            "image/heic",
            b"\x00\x00\x00\x10ftypheic\x00\x00\x00\x00".as_slice(),
        ),
    ];

    for (name, media_type, bytes) in cases {
        // Claude takes native images, so undecodable AVIF/HEIC falls back to its path + notice.
        let home = Home::new();
        FakeClaude::install(&home, &turns(&["Seen"]));
        let _steady = start(&home);
        let thread = Follower::of_a_new_thread(&home);
        let file = upload(&thread.client, name, bytes);
        assert_eq!(file.media_type, media_type);
        send(&thread, name, &[&file]);
        let items = thread.wait_for_turns(1);
        let path = path_of(&thread.client, &file).unwrap();
        assert_eq!(
            claude_was_sent(&home),
            [
                json!({ "type": "text", "text": name }),
                json!({ "type": "text", "text": mention(&path) }),
            ]
        );
        let notices = notices_of(&items);
        assert_eq!(notices.len(), 1, "{name}: {notices:?}");
        assert_eq!(notices[0].0, NoticeLevel::Warning);
        assert!(notices[0].1.contains(media_type), "{name}: {notices:?}");

        // Image-capable ACP accepts any `image/*` natively, so it must still get path + notice.
        for takes_images in [true, false] {
            let home = Home::new();
            let mut scenario = Scenario::acp_v1().with_turn(says("Seen"));
            scenario.acp.supports_image = takes_images;
            let scenario_file = home.root().join("scenario.json");
            scenario.write_to_file(&scenario_file).unwrap();
            let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
            let (agent, log) = (home.root().join("agent"), home.root().join("stdin.jsonl"));
            write_script(
                &agent,
                &format!(
                    r#"exec "{}" --scenario "{}" --stdin-log "{}" "$@""#,
                    steady.with_file_name("stead-fake-harness").display(),
                    scenario_file.display(),
                    log.display(),
                ),
            );
            home.configure(&format!(
                "[profiles.agent]\nharness = \"acp\"\nbinary_path = \"{}\"\n",
                agent.display()
            ));
            let _steady = start(&home);
            let thread =
                Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("agent")));
            let file = upload(&thread.client, name, bytes);
            assert_eq!(file.media_type, media_type);
            send(&thread, name, &[&file]);
            let items = thread.wait_for_turns(1);
            let path = path_of(&thread.client, &file).unwrap();
            let log = read_complete_stdin_log(&log).unwrap();
            let sent = &log
                .iter()
                .find(|entry| entry.raw["method"] == "session/prompt")
                .unwrap()
                .raw["params"]["prompt"];
            assert_eq!(sent[0], json!({ "type": "text", "text": name }));
            assert_eq!(
                sent[1]["type"], "resource_link",
                "{name} takes={takes_images}: {sent}"
            );
            assert_eq!(sent[1]["uri"], format!("file://{}", path.display()));
            let notices: Vec<_> = notices_of(&items)
                .into_iter()
                .filter(|(_, text)| text.contains("decode"))
                .collect();
            if takes_images {
                assert_eq!(notices.len(), 1, "{name}: {notices:?}");
                assert_eq!(notices[0].0, NoticeLevel::Warning);
                assert!(notices[0].1.contains(media_type), "{name}: {notices:?}");
            } else {
                assert!(notices.is_empty(), "{name}: {notices:?}");
            }
        }
    }
}

// --- The images that tools return ------------------------------------------------------------

/// A block of a tool's result that is an image, as Claude has it.
fn image_block(bytes: &[u8]) -> Value {
    json!({ "type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": BASE64_STANDARD.encode(bytes),
    } })
}

/// A call to a screenshot tool with this result.
fn screenshot(id: &str, result: Value) -> [Action; 2] {
    [
        Action::tool_use(id, "mcp__browser__screenshot", json!({})),
        Action::tool_result(id, result, false),
    ]
}

/// A Turn that does this and then answers.
fn turn_of(actions: impl IntoIterator<Item = Action>) -> TurnSpec {
    let turn = actions
        .into_iter()
        .fold(TurnSpec::new(), TurnSpec::with_action);
    turn.with_action(Action::text(["Done"]))
}

/// The output of the tool call with this id, and the files it returned.
fn returned_by(items: &[Item], id: &str) -> (String, Vec<ToolAttachment>) {
    let mut found = items.iter().filter_map(|item| match &item.kind {
        ItemKind::ToolCall {
            call_id,
            output,
            attachments,
            ..
        } if call_id.as_str() == id => Some((output.clone(), attachments.clone())),
        _ => None,
    });
    found.next().expect("the call is in the log")
}

/// The files under `directory` that have `bytes` in them, or their base64.
fn files_holding(directory: &Path, bytes: &[u8]) -> Vec<PathBuf> {
    let encoded = BASE64_STANDARD.encode(bytes);
    let holds = |content: &[u8], needle: &[u8]| {
        content.windows(needle.len()).any(|window| window == needle)
    };
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_holding(&path, bytes));
        } else if let Ok(content) = fs::read(&path)
            && (holds(&content, bytes) || holds(&content, encoded.as_bytes()))
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn an_image_that_a_tool_returns_is_stored_with_the_call() {
    let home = Home::new();
    let (first, second) = (valid_png(1), valid_png(2));
    let text = json!({ "type": "text", "text": "Two pages" });
    let pages = json!([image_block(&first), text, image_block(&second)]);
    let calls = [
        screenshot("toolu_1", pages),
        screenshot("toolu_2", json!([image_block(&first)])),
    ];
    let turn = turn_of(calls.concat());
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Look");
    let items = thread.wait_for_turns(1);

    let (output, images) = returned_by(&items, "toolu_1");
    assert_eq!(output, "Two pages");
    let [ToolAttachment::Content(one), ToolAttachment::Content(two)] = &images[..] else {
        panic!("not two images: {images:?}");
    };
    assert_eq!(
        *one,
        StoredAttachment {
            content_ref: one.content_ref.clone(),
            name: "image.png".to_owned(),
            media_type: "image/png".to_owned(),
            size: first.len() as u64,
            dimensions: Some(ImageDimensions {
                width: 3,
                height: 2
            }),
        }
    );
    let path = path_of(&thread.client, one).unwrap();
    assert_eq!(fs::read(&path).unwrap(), first);
    let other = path_of(&thread.client, two).unwrap();
    assert_eq!(fs::read(other).unwrap(), second);
    // The same image again is the same Attachment, and no output.
    let again = vec![ToolAttachment::Content(one.clone())];
    assert_eq!(returned_by(&items, "toolu_2"), (String::new(), again));
    assert_eq!(stored(&home).len(), 2);
    // Nothing else beside it has the bytes: not the database, with the Thread log and the search
    // index.
    assert_eq!(
        files_holding(&home.paths().data.canonicalize().unwrap(), &first),
        std::slice::from_ref(&path)
    );

    // They stay as long as a Thread has them, a Fork too.
    let last = items
        .iter()
        .rfind(|item| matches!(item.kind, ItemKind::AssistantMessage { .. }));
    let fork = thread.fork(last.unwrap().id.clone(), None);
    let fork = Follower::follow(home.connect().0, fork.id);
    let copied = fork.wait_until("the copied calls", |items| {
        let is_call = |item: &&Item| matches!(item.kind, ItemKind::ToolCall { .. });
        items.iter().filter(is_call).count() == 2
    });
    assert_eq!(returned_by(&copied, "toolu_1").1, images);
    home.advance_clock(2 * DAY);
    std::thread::sleep(Duration::from_millis(100));
    delete(&thread.client, &thread.thread_id);
    home.advance_clock(2 * DAY);
    std::thread::sleep(Duration::from_millis(100));
    assert!(path.is_file());
    delete(&fork.client, &fork.thread_id);
    home.advance_clock(DAY);
    wait_for("the end of the images", || {
        stored(&home).is_empty().then_some(())
    });
}

#[test]
fn an_image_that_a_tool_returns_to_pi_or_a_subagent_is_stored_too() {
    let home = Home::new();
    let shot = valid_png(1);
    let subagent = SubagentSpec {
        task_id: "agent_1".to_owned(),
        tool_use_id: "toolu_agent".to_owned(),
        description: "Look".to_owned(),
        subagent_type: None,
        prompt: None,
        is_backgrounded: false,
        actions: screenshot("toolu_1", json!([image_block(&shot)])).into(),
        status: "completed".to_owned(),
        summary: "Seen".to_owned(),
        summary_is_report: true,
        report_message_uuids: Vec::new(),
    };
    let turn = turn_of([
        Action::tool_use("toolu_agent", "Agent", json!({})),
        Action::Subagent(subagent),
        Action::tool_result("toolu_agent", json!("Seen"), false),
    ]);
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let block = json!({
        "type": "image", "data": BASE64_STANDARD.encode(&shot), "mimeType": "image/png",
    });
    let note = json!({ "type": "text", "text": "Read image file [image/png]" });
    let turn = turn_of(screenshot("call_1", json!([note, block])));
    FakePi::install(&home, &Scenario::pi().with_turn(turn));
    let _steady = start(&home);

    let claude = Follower::of_a_new_thread(&home);
    claude.send("Look");
    let items = claude.wait_for_turns(1);
    let is_scoped = |item: &Item| {
        item.scope.is_some()
            && matches!(&item.kind, ItemKind::ToolCall { call_id, .. }
                if call_id.as_str() == "toolu_1")
    };
    assert!(items.iter().any(is_scoped), "{items:#?}");
    let (_, of_subagent) = returned_by(&items, "toolu_1");
    let stored_shot = of_subagent[0].stored().expect("it is stored");
    let path = path_of(&claude.client, stored_shot).unwrap();
    assert_eq!(fs::read(path).unwrap(), shot);

    let pi = Follower::of_a_new_thread_with(home.connect().0, Some(on_profile("pi")));
    pi.send("Look");
    let (output, of_pi) = returned_by(&pi.wait_for_turns(1), "call_1");
    assert_eq!(output, "Read image file [image/png]");
    assert_eq!(of_pi, of_subagent);
    assert_eq!(stored(&home).len(), 1);
}

#[test]
fn a_returned_image_over_10_mib_is_left_out_and_the_call_says_so() {
    let home = Home::new();
    let of_size = |len: usize| {
        let mut image = png(1);
        image.resize(len, 7);
        image
    };
    let result = |len: usize| json!([image_block(&of_size(len))]);
    let calls = [
        screenshot("toolu_1", result(MAX_ATTACHMENT_LEN)),
        screenshot("toolu_2", result(MAX_ATTACHMENT_LEN + 1)),
    ];
    let turn = turn_of(calls.concat());
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let _steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Look");
    wait_for_turns_within(&thread, 1, Duration::from_secs(60));

    let items = thread.items();
    let (_, kept) = returned_by(&items, "toolu_1");
    assert_eq!(kept[0].stored().unwrap().size, MAX_ATTACHMENT_LEN as u64);
    let left_out = ToolAttachment::LeftOut {
        media_type: "image/png".to_owned(),
        size: MAX_ATTACHMENT_LEN as u64 + 1,
    };
    assert_eq!(
        returned_by(&items, "toolu_2"),
        (String::new(), vec![left_out])
    );
    assert_eq!(stored(&home).len(), 1);
}

/// The holder keeps what the Harness says until the next Steady has stored it.
#[test]
fn an_image_that_a_tool_returns_while_steady_restarts_is_stored_once() {
    let home = Home::new();
    let shot = valid_png(1);
    let late = json!([image_block(&shot), image_block(&valid_png(2))]);
    let [call, result] = screenshot("toolu_2", late);
    let mut actions = screenshot("toolu_1", json!([image_block(&shot)])).to_vec();
    actions.extend([call, Action::Delay { ms: 1500 }, result]);
    let turn = turn_of(actions);
    FakeClaude::install(&home, &Scenario::claude().with_turn(turn));
    let steady = start(&home);
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Look");
    let before = thread.wait_until("the second call", |items| {
        let is_second = |item: &Item| {
            matches!(&item.kind, ItemKind::ToolCall { call_id, .. }
                if call_id.as_str() == "toolu_2")
        };
        items.iter().any(is_second)
    });
    let (_, first) = returned_by(&before, "toolu_1");
    let id = thread.stop_with(steady);
    assert_eq!(stored(&home).len(), 1);
    let has_second = || !files_holding(&home.paths().state, &valid_png(2)).is_empty();
    wait_for("the second result in the spool", || {
        has_second().then_some(())
    });
    // Steady was away for longer than a file that nothing uses is kept.
    home.advance_clock(2 * DAY);

    let _steady = start(&home);
    let thread = Follower::follow(home.connect().0, id);
    let items = thread.wait_for_turns(1);
    assert_eq!(returned_by(&items, "toolu_1").1, first);
    let (_, second) = returned_by(&items, "toolu_2");
    assert_eq!(second[0], first[0]);
    let other = path_of(&thread.client, second[1].stored().unwrap()).unwrap();
    assert_eq!(fs::read(other).unwrap(), valid_png(2));
    assert_eq!(stored(&home).len(), 2);
}
