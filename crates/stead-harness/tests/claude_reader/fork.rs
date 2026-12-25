//! Fork anchor translation maps from parent `claude_uuid` anchors to forked session anchors.

use std::collections::BTreeMap;
use std::fs;

use serde_json::{Value, json};
use stead_harness::claude::ClaudeReader;
use stead_harness::event::{Anchor, NativeSessionId};
use stead_harness::reader::{FlagReason, ReaderError, SessionReader};

use crate::home::{
    Home, SESSION, after, meta, outline, prompt, queued, recorded, text, tool_result, tool_use,
    written_by,
};

const FORK: &str = "33333333-3333-4333-8333-333333333333";
const GRANDPARENT: &str = "22222222-2222-4222-8222-222222222222";
const THIRD: &str = "44444444-4444-4444-8444-444444444444";

fn map_of(pairs: &[(&str, &str)]) -> BTreeMap<Anchor, Anchor> {
    pairs
        .iter()
        .map(|(old, new)| (Anchor::claude_uuid(*old), Anchor::claude_uuid(*new)))
        .collect()
}

fn forked_record(parent: &str, old_uuid: &str, mut record: Value) -> Value {
    record["forkedFrom"] = json!({"sessionId": parent, "messageUuid": old_uuid});
    record
}

#[test]
fn remapped_fork_maps_old_anchors_to_new_anchors_and_skips_new_and_non_item_records() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "Read notes")),
            after(
                Some("u1"),
                tool_use(
                    "a1",
                    1,
                    "toolu_1",
                    "Read",
                    json!({"file_path": "notes.txt"}),
                ),
            ),
            after(Some("a1"), tool_result("r1", 2, "toolu_1", "12")),
            after(Some("r1"), text("a2", 3, "msg_2", "It says 12.")),
            after(Some("a2"), prompt("u2", 4, "Thanks")),
            after(Some("u2"), text("a3", 5, "msg_3", "Welcome.")),
        ],
    );
    let non_item = forked_record(
        SESSION,
        "x1",
        after(
            Some("f_a2"),
            json!({
                "type": "attachment",
                "uuid": "f_x1",
                "timestamp": crate::home::at(3),
                "sessionId": FORK,
                "version": "2.1.348",
                "attachment": {"type": "date"},
            }),
        ),
    );
    let mut peer_message = forked_record(
        SESSION,
        "peer-1",
        after(Some("f_x1"), prompt("f_peer_1", 3, "Peer sync")),
    );
    peer_message["origin"] = json!({"kind": "peer"});
    let mut queued_bash = forked_record(
        SESSION,
        "qb-1",
        after(Some("f_peer_1"), queued("f_qb_1", "", 3, "ls")),
    );
    queued_bash["attachment"]["commandMode"] = json!("bash");
    home.session(
        FORK,
        &[
            forked_record(SESSION, "u1", after(None, prompt("f_u1", 0, "Read notes"))),
            forked_record(
                SESSION,
                "m1",
                after(
                    Some("f_u1"),
                    meta("f_m1", 0, "<system-reminder>hi</system-reminder>"),
                ),
            ),
            forked_record(
                SESSION,
                "bash-1",
                after(
                    Some("f_m1"),
                    prompt("f_bash_1", 0, "<bash-input>ls</bash-input>"),
                ),
            ),
            forked_record(
                SESSION,
                "empty-1",
                after(Some("f_bash_1"), prompt("f_empty_1", 0, "(no content)")),
            ),
            forked_record(
                SESSION,
                "a1",
                after(
                    Some("f_empty_1"),
                    tool_use(
                        "f_a1",
                        1,
                        "toolu_1",
                        "Read",
                        json!({"file_path": "notes.txt"}),
                    ),
                ),
            ),
            forked_record(
                SESSION,
                "r1",
                after(Some("f_a1"), tool_result("f_r1", 2, "toolu_1", "12")),
            ),
            forked_record(
                SESSION,
                "a2",
                after(Some("f_r1"), text("f_a2", 3, "msg_2", "It says 12.")),
            ),
            non_item,
            peer_message,
            queued_bash,
            after(Some("f_qb_1"), prompt("f_u3", 10, "Different branch")),
            after(Some("f_u3"), text("f_a4", 11, "msg_4", "Branched.")),
        ],
    );

    let parent = NativeSessionId::new(SESSION);
    let forked = NativeSessionId::new(FORK);
    let map = home.reader().fork_anchor_map(&parent, &forked).unwrap();
    assert_eq!(
        map,
        map_of(&[
            ("u1", "f_u1"),
            ("a1", "f_a1"),
            ("r1", "f_r1"),
            ("a2", "f_a2"),
        ])
    );

    // Using the translated fork-point anchor reads only what the forked session added.
    let translated_cut = &map[&Anchor::claude_uuid("a2")];
    let added = home.reader().read(&forked, Some(translated_cut)).unwrap();
    assert_eq!(
        outline(&added),
        [
            "turn_started @f_u3",
            "user Different branch @f_u3",
            "text Branched. @f_a4",
            "turn_finished completed @f_a4",
        ]
    );

    // Works even if the parent transcript is no longer on disk, because forkedFrom names it.
    fs::remove_file(home.transcript(SESSION)).unwrap();
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        map
    );
}

#[test]
fn cli_fork_without_forked_from_maps_copied_parent_anchors_to_themselves() {
    let home = Home::new();
    let mut parent_records = vec![
        after(None, prompt("u1", 0, "One")),
        after(Some("u1"), text("a1", 1, "msg_1", "First")),
        after(Some("a1"), prompt("u2", 2, "Two")),
        after(Some("u2"), text("a2", 3, "msg_2", "Second")),
    ];
    home.session(SESSION, &parent_records);
    // CLI `--resume --fork-session --resume-session-at a1` preserves uuids and writes no forkedFrom.
    home.session(
        FORK,
        &[
            after(None, prompt("u1", 0, "One")),
            after(Some("u1"), text("a1", 1, "msg_1", "First")),
            after(Some("a1"), prompt("u3", 10, "Branch")),
            after(Some("u3"), text("a3", 11, "msg_3", "Branched")),
        ],
    );

    let parent = NativeSessionId::new(SESSION);
    let forked = NativeSessionId::new(FORK);
    let expected = map_of(&[("u1", "u1"), ("a1", "a1")]);
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        expected
    );

    // Rewinding the parent later does not erase anchors the fork already copied from it.
    parent_records.push(after(None, prompt("u4", 20, "Parent restarted")));
    home.session(SESSION, &parent_records);
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        expected
    );
}

#[test]
fn chained_fork_maps_from_immediate_parent_even_when_grandparent_forked_from_remains() {
    let home = Home::new();
    // S0 -> remapped fork -> S1 -> CLI fork (verbatim copy keeping S0's forkedFrom) -> S2.
    home.session(
        GRANDPARENT,
        &[
            after(None, prompt("g1", 0, "Root")),
            after(Some("g1"), text("g2", 1, "msg_1", "Answer")),
        ],
    );
    home.session(
        SESSION,
        &[
            forked_record(GRANDPARENT, "g1", after(None, prompt("p1", 0, "Root"))),
            forked_record(
                GRANDPARENT,
                "g2",
                after(Some("p1"), text("p2", 1, "msg_1", "Answer")),
            ),
            after(Some("p2"), prompt("p3", 5, "Middle")),
        ],
    );
    home.session(
        FORK,
        &[
            forked_record(GRANDPARENT, "g1", after(None, prompt("p1", 0, "Root"))),
            forked_record(
                GRANDPARENT,
                "g2",
                after(Some("p1"), text("p2", 1, "msg_1", "Answer")),
            ),
            after(Some("p2"), prompt("c1", 10, "Child")),
        ],
    );
    let parent = NativeSessionId::new(SESSION);
    let forked = NativeSessionId::new(FORK);
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        map_of(&[("p1", "p1"), ("p2", "p2")])
    );

    // A remapped fork of S1 tags forkedFrom with S1 and maps S1's uuids to S3's uuids.
    home.session(
        THIRD,
        &[
            forked_record(SESSION, "p1", after(None, prompt("d1", 0, "Root"))),
            forked_record(
                SESSION,
                "p2",
                after(Some("d1"), text("d2", 1, "msg_1", "Answer")),
            ),
        ],
    );
    assert_eq!(
        home.reader()
            .fork_anchor_map(&parent, &NativeSessionId::new(THIRD))
            .unwrap(),
        map_of(&[("p1", "d1"), ("p2", "d2")])
    );
}

#[test]
fn rewound_records_in_the_fork_are_left_out_of_the_translation_map() {
    let home = Home::new();
    let mut records = vec![
        forked_record(SESSION, "u1", after(None, prompt("f_u1", 0, "One"))),
        forked_record(
            SESSION,
            "a1",
            after(Some("f_u1"), text("f_a1", 1, "msg_1", "First")),
        ),
        forked_record(SESSION, "u2", after(Some("f_a1"), prompt("f_u2", 2, "Two"))),
        forked_record(
            SESSION,
            "a2",
            after(Some("f_u2"), text("f_a2", 3, "msg_2", "Second")),
        ),
        after(Some("f_a1"), prompt("f_u3", 10, "After rewind")),
    ];
    home.session(FORK, &records);

    let parent = NativeSessionId::new(SESSION);
    let forked = NativeSessionId::new(FORK);
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        map_of(&[("u1", "f_u1"), ("a1", "f_a1")])
    );

    // Rewound past every copied record: empty map, still without needing parent on disk.
    records.push(after(None, prompt("f_u4", 20, "Start over")));
    home.session(FORK, &records);
    assert_eq!(
        home.reader().fork_anchor_map(&parent, &forked).unwrap(),
        BTreeMap::new()
    );
}

#[test]
fn queued_and_joined_prompts_keep_their_sent_anchors_across_remapped_forks() {
    let home = Home::new();
    let block = |t: &str| json!({"type": "text", "text": t});
    // Splittable joined record (3 blocks for 2 mergedSendUuids + uuid).
    let mut split_joined = forked_record(
        SESSION,
        "sent-3",
        after(Some("f_u1"), prompt("f_sent_3", 3, "")),
    );
    split_joined["mergedSendUuids"] = json!(["sent-1", "sent-2"]);
    split_joined["message"]["content"] = json!([block("One\n"), block("Two\n"), block("Three")]);

    // Unsplittable joined record (plain string content).
    let mut unsplit_joined = forked_record(
        SESSION,
        "sent-6",
        after(Some("f_sent_3"), prompt("f_sent_6", 6, "A\nB\nC")),
    );
    unsplit_joined["mergedSendUuids"] = json!(["sent-4", "sent-5"]);

    // Queued prompt with source_uuid vs without source_uuid.
    let queued_with_source = forked_record(
        SESSION,
        "q1",
        after(Some("f_sent_6"), queued("f_q1", "src-1", 7, "Steered")),
    );
    let mut queued_no_source = forked_record(
        SESSION,
        "q2",
        after(Some("f_q1"), queued("f_q2", "", 8, "Legacy")),
    );
    queued_no_source["attachment"]
        .as_object_mut()
        .unwrap()
        .remove("source_uuid");

    home.session(
        FORK,
        &[
            forked_record(SESSION, "u1", after(None, prompt("f_u1", 0, "Start"))),
            split_joined,
            unsplit_joined,
            queued_with_source,
            queued_no_source,
        ],
    );

    let map = home
        .reader()
        .fork_anchor_map(&NativeSessionId::new(SESSION), &NativeSessionId::new(FORK))
        .unwrap();
    assert_eq!(
        map,
        map_of(&[
            ("u1", "f_u1"),
            ("sent-1", "sent-1"),
            ("sent-2", "sent-2"),
            ("sent-3", "f_sent_3"),
            ("sent-4", "sent-4"),
            ("sent-5", "sent-5"),
            ("sent-6", "f_sent_6"),
            ("src-1", "src-1"),
            ("q2", "f_q2"),
        ])
    );
}

#[test]
fn fork_anchor_map_reports_missing_undecodable_and_unsupported_sessions() {
    let home = Home::new();
    let parent = NativeSessionId::new(SESSION);
    let forked = NativeSessionId::new(FORK);

    // Missing forked session.
    assert!(matches!(
        home.reader().fork_anchor_map(&parent, &forked),
        Err(ReaderError::SessionNotFound(id)) if id == forked
    ));

    // Forked session without forkedFrom needs parent on disk.
    home.session(FORK, &[after(None, prompt("u1", 0, "Hi"))]);
    assert!(matches!(
        home.reader().fork_anchor_map(&parent, &forked),
        Err(ReaderError::SessionNotFound(id)) if id == parent
    ));

    // Undecodable forked session.
    fs::write(home.transcript(FORK), "not json\n").unwrap();
    assert!(matches!(
        home.reader().fork_anchor_map(&parent, &forked),
        Err(ReaderError::Flagged(FlagReason::Undecodable { .. }))
    ));

    // Unsupported Claude Code version in forked session.
    home.session(
        FORK,
        &[written_by(
            "2.1.100",
            forked_record(SESSION, "u1", after(None, prompt("f_u1", 0, "Old"))),
        )],
    );
    assert!(matches!(
        home.reader().fork_anchor_map(&parent, &forked),
        Err(ReaderError::Flagged(FlagReason::Unsupported { .. }))
    ));
}

#[test]
fn fork_anchor_map_translates_against_the_recorded_claude_session_fixture() {
    for version in recorded() {
        let recorded_home = version.join("home");
        let recorded_reader = ClaudeReader::new(&recorded_home);
        let root = recorded_reader
            .discover()
            .unwrap()
            .into_iter()
            .find(|session| session.parent.is_none())
            .unwrap();
        let parent_events = recorded_reader.read(&root.session_id, None).unwrap();
        let parent_anchors: Vec<Anchor> = {
            let mut anchors = Vec::new();
            for event in &parent_events {
                let anchor = event.event.anchor.clone().unwrap();
                if !anchors.contains(&anchor) {
                    anchors.push(anchor);
                }
            }
            anchors
        };
        assert!(parent_anchors.len() >= 2);
        let cut = parent_anchors[parent_anchors.len() - 2].clone();

        // Copy the recorded parent transcript into a fresh home and synthesize both a CLI
        // identity fork and an SDK-style remapped fork up to `cut`.
        let home = Home::new();
        let src_path = recorded_home
            .join("projects/-work")
            .join(format!("{}.jsonl", root.session_id));
        let raw = fs::read_to_string(&src_path).unwrap();
        fs::create_dir_all(home.project()).unwrap();
        fs::write(home.transcript(root.session_id.as_str()), &raw).unwrap();

        let mut kept_lines: Vec<Value> = Vec::new();
        for line in raw.lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let is_cut = value["uuid"].as_str() == Some(cut.value.as_str());
            kept_lines.push(value);
            if is_cut {
                break;
            }
        }

        // 1. CLI fork: original uuids, no forkedFrom, plus a new prompt after `cut`.
        let mut cli_fork = kept_lines.clone();
        for rec in &mut cli_fork {
            if rec.get("sessionId").is_some() {
                rec["sessionId"] = json!(FORK);
            }
        }
        cli_fork.push(after(
            Some(cut.value.as_str()),
            prompt("cli-branch-prompt", 60, "Continue here"),
        ));
        home.session(FORK, &cli_fork);

        let cli_map = home
            .reader()
            .fork_anchor_map(&root.session_id, &NativeSessionId::new(FORK))
            .unwrap();
        let cut_pos = parent_anchors.iter().position(|a| *a == cut).unwrap();
        let expected_kept = &parent_anchors[..=cut_pos];
        for anchor in expected_kept {
            assert_eq!(
                cli_map.get(anchor),
                Some(anchor),
                "CLI fork missing {anchor:?}"
            );
        }
        assert_eq!(cli_map.len(), expected_kept.len());
        assert!(!cli_map.contains_key(&Anchor::claude_uuid("cli-branch-prompt")));

        // 2. SDK-style remapped fork: every uuid replaced and recorded in forkedFrom.
        let mut uuid_remap: BTreeMap<String, String> = BTreeMap::new();
        for (idx, rec) in kept_lines.iter().enumerate() {
            if let Some(old) = rec["uuid"].as_str() {
                uuid_remap.insert(old.to_owned(), format!("remapped-{idx:04}"));
            }
        }
        let mut remapped_fork: Vec<Value> = kept_lines
            .iter()
            .cloned()
            .map(|mut rec| {
                if rec.get("sessionId").is_some() {
                    rec["sessionId"] = json!(THIRD);
                }
                if let Some(old) = rec["uuid"].as_str().map(str::to_owned) {
                    let new_id = uuid_remap[&old].clone();
                    rec["uuid"] = json!(new_id);
                    rec["forkedFrom"] = json!({
                        "sessionId": root.session_id.as_str(),
                        "messageUuid": old,
                    });
                }
                if let Some(old_parent) = rec["parentUuid"].as_str()
                    && let Some(new_parent) = uuid_remap.get(old_parent)
                {
                    rec["parentUuid"] = json!(new_parent);
                }
                rec
            })
            .collect();
        let remapped_cut = uuid_remap[&cut.value].clone();
        remapped_fork.push(after(
            Some(&remapped_cut),
            prompt("sdk-branch-prompt", 60, "Continue remapped"),
        ));
        home.session(THIRD, &remapped_fork);

        let sdk_map = home
            .reader()
            .fork_anchor_map(&root.session_id, &NativeSessionId::new(THIRD))
            .unwrap();
        for anchor in expected_kept {
            let expected_new = Anchor::claude_uuid(&uuid_remap[&anchor.value]);
            assert_eq!(
                sdk_map.get(anchor),
                Some(&expected_new),
                "SDK fork mismatch for {anchor:?}"
            );
        }
        assert_eq!(sdk_map.len(), expected_kept.len());
        assert!(!sdk_map.contains_key(&Anchor::claude_uuid("sdk-branch-prompt")));
        // Cutting mid-Turn before the final answer leaves that Turn open until the new prompt.
        let after_cut = home
            .reader()
            .read(&NativeSessionId::new(THIRD), Some(&sdk_map[&cut]))
            .unwrap();
        assert_eq!(
            outline(&after_cut),
            [
                "turn_finished interrupted @sdk-branch-prompt",
                "turn_started @sdk-branch-prompt",
                "user Continue remapped @sdk-branch-prompt",
            ]
        );
    }
}
