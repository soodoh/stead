//! Replays recorded transcripts through an adapter's public API.
//!
//! A transcript has one record per line:
//!
//! - `{"launch":…}`: a new Harness process, with what it was launched for;
//! - `{"command":…}`: a command from Steady;
//! - `{"stdin":…}`: a line the adapter wrote;
//! - `{"stdout":…}`: a line the Harness wrote;
//! - `{"eof":true}`: the end of the Harness's stdout.
//!
//! `<scenario>.events.jsonl` beside it pins the Harness events. After a deliberate change to
//! them, rewrite it with `UPDATE_HARNESS_EVENTS=<version>/<scenario>` and review the diff.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{Event, EventKind, TurnOutcome, WithdrawalOutcome};

/// One record of a transcript whose `launch` records hold an `L`.
pub enum Record<L> {
    Launch(L),
    Command(Command),
    /// The exact bytes of the line, newline included.
    Stdin(Vec<u8>),
    Stdout(Vec<u8>),
    Eof,
}

/// Reads a record without reserializing what it holds, so the bytes stay as recorded.
fn record<L: DeserializeOwned>(line: &str) -> Record<L> {
    let (kind, value) = line
        .strip_prefix("{\"")
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|rest| rest.split_once("\":"))
        .unwrap_or_else(|| panic!("not a record: {line}"));
    let bytes = || format!("{value}\n").into_bytes();
    match kind {
        "launch" => Record::Launch(serde_json::from_str(value).unwrap()),
        "command" => Record::Command(serde_json::from_str(value).unwrap()),
        "stdin" => Record::Stdin(bytes()),
        "stdout" => Record::Stdout(bytes()),
        "eof" => Record::Eof,
        other => panic!("unknown record {other:?}"),
    }
}

pub struct Transcript<L> {
    /// `<version>/<scenario>`.
    pub name: String,
    pub version: String,
    pub scenario: String,
    path: PathBuf,
    pub records: Vec<Record<L>>,
}

impl<L: DeserializeOwned> Transcript<L> {
    /// Reads the `text` of the transcript at `path`.
    pub fn new(version: &str, scenario: &str, path: PathBuf, text: &str) -> Self {
        Self {
            name: format!("{version}/{scenario}"),
            version: version.to_owned(),
            scenario: scenario.to_owned(),
            path,
            records: text.lines().map(record).collect(),
        }
    }
}

/// The recorded transcripts of one Harness.
pub struct Fixtures {
    dir: PathBuf,
}

impl Fixtures {
    pub fn of(harness: &str) -> Self {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        Self {
            dir: fixtures.join(harness),
        }
    }

    fn versions(&self) -> Vec<String> {
        let mut versions: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        versions.sort();
        assert!(!versions.is_empty(), "no recorded version");
        versions
    }

    fn transcript_path(&self, version: &str, scenario: &str) -> PathBuf {
        self.dir.join(version).join(format!("{scenario}.jsonl"))
    }

    /// The scenarios recorded for a version, from its files, so that none goes unchecked. A
    /// version being recorded may not have them all yet, which
    /// [`assert_every_version_has`](Self::assert_every_version_has) reports on its own.
    fn scenarios(&self, version: &str) -> Vec<String> {
        let mut scenarios: Vec<String> = fs::read_dir(self.dir.join(version))
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let scenario = name.strip_suffix(".jsonl")?;
                (!scenario.ends_with(".events")).then(|| scenario.to_owned())
            })
            .collect();
        scenarios.sort();
        scenarios
    }

    /// Every recorded transcript.
    pub fn transcripts<L: DeserializeOwned>(&self) -> Vec<Transcript<L>> {
        let mut transcripts = Vec::new();
        for version in self.versions() {
            for scenario in self.scenarios(&version) {
                let path = self.transcript_path(&version, &scenario);
                let text = fs::read_to_string(&path).unwrap();
                transcripts.push(Transcript::new(&version, &scenario, path, &text));
            }
        }
        transcripts
    }

    /// Every recorded transcript for one `scenario`, across all versions.
    #[allow(dead_code)] // Used by replay binaries with per-scenario tests.
    pub fn scenario_transcripts<L: DeserializeOwned>(&self, scenario: &str) -> Vec<Transcript<L>> {
        let mut transcripts = Vec::new();
        for version in self.versions() {
            let path = self.transcript_path(&version, scenario);
            if !path.exists() {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            transcripts.push(Transcript::new(&version, scenario, path, &text));
        }
        transcripts
    }

    /// Asserts that every recorded version has exactly the listed `scenarios`: none missing and no
    /// unlisted `.jsonl` scenario file on disk.
    pub fn assert_every_version_has(&self, scenarios: &[&str]) {
        for version in self.versions() {
            for scenario in scenarios {
                let path = self.transcript_path(&version, scenario);
                assert!(path.exists(), "missing {}", path.display());
            }
            for scenario in self.scenarios(&version) {
                assert!(
                    scenarios.contains(&scenario.as_str()),
                    "unlisted scenario {version}/{scenario} ({})",
                    self.transcript_path(&version, &scenario).display()
                );
            }
        }
    }
}

/// A tool call that returned images.
#[derive(Debug)]
#[allow(dead_code)] // Used by the replay binaries with a scenario for it.
pub struct Returned<'a> {
    /// The Subagent that called the tool, if one did.
    pub scope: Option<&'a str>,
    pub images: Vec<&'a [u8]>,
    /// What is left of the result.
    pub result: String,
}

/// The tool calls that returned images.
#[allow(dead_code)]
pub fn returned_images(events: &[Event]) -> Vec<Returned<'_>> {
    let returned = events.iter().filter_map(|event| match &event.kind {
        EventKind::ToolCallFinished { result, images, .. } if !images.is_empty() => {
            let scope = event.scope.as_ref().map(|scope| scope.as_str());
            let images = images.iter().map(|image| &image.data[..]);
            let result = result.as_ref().map(ToString::to_string);
            Some(Returned {
                scope,
                images: images.collect(),
                result: result.unwrap_or_default(),
            })
        }
        _ => None,
    });
    returned.collect()
}

/// A red square of 32 by 32 pixels, which the `tool_images` scenarios have a tool return. It is the
/// `RED_PNG` of xtask's `record.rs`.
#[allow(dead_code)]
pub const RED_PNG: &[u8] =
    b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00 \x00\x00\x00 \x08\x02\x00\
    \x00\x00\xfc\x18\xed\xa3\x00\x00\x00'IDATx\xda\xed\xcd\xb1\x09\x00\x00\x08\xc0\xb0\
    \xfe\xff\xb4^\xe1 \x04\xb2\xa7\xa9S\x09\x04\x02\x81@ \x10\x08\x04\x82/\xc1\x022\xc3\
    \xfc.p\xfd#=\x00\x00\x00\x00IEND\xaeB`\x82";

/// Where a replay saves the adapter's state and carries on from the saved copy.
#[derive(Debug, Clone, Copy)]
enum Cut {
    /// After this record, with its outputs drained, as when Steady commits.
    After(usize),
    /// Halfway through this record's line, as when a read ends there.
    Inside(usize),
}

fn save_and_restore<A: Adapter>(adapter: &mut A) {
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    *adapter = A::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap();
}

/// Whether every recorded command must write to stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Each replay binary uses one variant.
pub enum Writes {
    /// Every command writes once, even if later (pi), except a withdrawal whose outcome is known
    /// without asking.
    Every,
    /// A command may write nothing (as when Claude defers an access level until plan mode
    /// ends); any write for a command must name the latest one.
    MayBeSilent,
}

struct StepContext<'a> {
    transcript: &'a str,
    cut: Option<Cut>,
    record: Option<usize>,
}

impl fmt::Display for StepContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} cut {:?}", self.transcript, self.cut)?;
        if let Some(number) = self.record {
            write!(f, ", record {}", number + 1)?;
        }
        Ok(())
    }
}

/// Mutable replay state after processing a prefix of a transcript, cloneable so each cut only
/// replays the suffix after it.
#[derive(Clone)]
struct ReplayCursor<A> {
    adapter: Option<A>,
    // Lines the transcript hasn't shown yet, with the command that caused each write.
    unwritten: VecDeque<(Option<CommandId>, Vec<u8>)>,
    commands: Vec<CommandId>,
    withdrawals: Vec<CommandId>,
    last_command: Option<CommandId>,
    written: Vec<CommandId>,
    outputs_len: usize,
}

impl<A: Adapter> ReplayCursor<A> {
    fn new() -> Self {
        Self {
            adapter: None,
            unwritten: VecDeque::new(),
            commands: Vec::new(),
            withdrawals: Vec::new(),
            last_command: None,
            written: Vec::new(),
            outputs_len: 0,
        }
    }

    fn step<L>(
        &mut self,
        record: &Record<L>,
        launch: &impl Fn(&L) -> A,
        cut_inside: bool,
        expected_writes: Writes,
        context: &StepContext<'_>,
        outputs: &mut Vec<AdapterOutput>,
    ) {
        if let Record::Stdin(recorded) = record {
            let (writer, line) = self
                .unwritten
                .pop_front()
                .unwrap_or_else(|| panic!("{context}: the adapter wrote nothing"));
            assert_eq!(
                String::from_utf8_lossy(&line),
                String::from_utf8_lossy(recorded),
                "{context}"
            );
            if expected_writes == Writes::MayBeSilent
                && let Some(writer) = writer
            {
                assert_eq!(
                    Some(&writer),
                    self.last_command.as_ref(),
                    "{context}: write named another command"
                );
            }
            return;
        }

        assert!(
            self.unwritten.is_empty(),
            "{context}: unrecorded {:?}",
            self.unwritten
        );
        match record {
            Record::Launch(launched) => self.adapter = Some(launch(launched)),
            Record::Command(command) => {
                self.commands.push(command.id.clone());
                if matches!(command.body, CommandBody::WithdrawSteer { .. }) {
                    self.withdrawals.push(command.id.clone());
                }
                self.last_command = Some(command.id.clone());
                self.adapter
                    .as_mut()
                    .unwrap()
                    .handle_command(command.clone());
            }
            Record::Stdout(line) => {
                let adapter = self.adapter.as_mut().unwrap();
                let half = if cut_inside { line.len() / 2 } else { 0 };
                if half > 0 {
                    adapter.feed_output(OutputStream::Stdout, &line[..half]);
                    save_and_restore(adapter);
                }
                adapter.feed_output(OutputStream::Stdout, &line[half..]);
            }
            Record::Eof => self
                .adapter
                .as_mut()
                .unwrap()
                .finish_output(OutputStream::Stdout),
            Record::Stdin(_) => unreachable!("handled above"),
        }
        let drained = self.adapter.as_mut().unwrap().drain_outputs();
        for output in &drained {
            if let AdapterOutput::WriteBytes(write) = output {
                if let Some(id) = &write.command_id {
                    self.written.push(id.clone());
                }
                let lines = write.bytes.split_inclusive(|&byte| byte == b'\n');
                self.unwritten
                    .extend(lines.map(|line| (write.command_id.clone(), line.to_vec())));
            }
        }
        self.outputs_len += drained.len();
        outputs.extend(drained);
    }

    fn finish(mut self, context: &StepContext<'_>, expected_writes: Writes) {
        assert!(
            self.unwritten.is_empty(),
            "{context}: unrecorded {:?}",
            self.unwritten
        );
        match expected_writes {
            Writes::Every => {
                self.commands
                    .retain(|id| self.written.contains(id) || !self.withdrawals.contains(id));
                assert_eq!(
                    self.written, self.commands,
                    "{context}: the commands of the writes"
                );
            }
            Writes::MayBeSilent => {
                let mut remaining = self.commands.iter();
                for id in &self.written {
                    assert!(
                        remaining.any(|command| command == id),
                        "{context}: unexpected or repeated write for {id:?}"
                    );
                }
            }
        }
    }
}

/// Replays a transcript without a cut, asserting that the adapter writes exactly the recorded
/// stdin lines, each at its place, and returns everything it put out.
fn replay<A: Adapter, L>(
    transcript: &Transcript<L>,
    launch: impl Fn(&L) -> A,
    expected_writes: Writes,
) -> Vec<AdapterOutput> {
    let mut cursor = ReplayCursor::new();
    let mut outputs = Vec::new();
    for (number, record) in transcript.records.iter().enumerate() {
        let context = StepContext {
            transcript: &transcript.name,
            cut: None,
            record: Some(number),
        };
        cursor.step(
            record,
            &launch,
            false,
            expected_writes,
            &context,
            &mut outputs,
        );
    }
    let context = StepContext {
        transcript: &transcript.name,
        cut: None,
        record: None,
    };
    cursor.finish(&context, expected_writes);
    outputs
}

/// The events of a transcript replayed without a cut.
pub fn replayed_events<A: Adapter, L>(
    transcript: &Transcript<L>,
    launch: impl Fn(&L) -> A,
    writes: Writes,
) -> Vec<Event> {
    replay(transcript, launch, writes)
        .into_iter()
        .filter_map(|output| match output {
            AdapterOutput::Event { event } => Some(event),
            _ => None,
        })
        .collect()
}

/// Asserts that every transcript replays to its pinned events, after rewriting the ones that
/// `UPDATE_HARNESS_EVENTS` names.
pub fn assert_pinned_events<A: Adapter, L>(
    mut transcripts: Vec<Transcript<L>>,
    launch: impl Fn(&L) -> A,
    writes: Writes,
) {
    let event_lines = |transcript: &Transcript<L>| -> String {
        replayed_events(transcript, &launch, writes)
            .iter()
            .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
            .collect()
    };
    // Rewriting one transcript's events leaves the others alone, stale or not.
    if let Ok(name) = std::env::var("UPDATE_HARNESS_EVENTS") {
        transcripts.retain(|transcript| transcript.name == name);
        let [transcript] = transcripts.as_slice() else {
            panic!("no transcript {name:?}");
        };
        let pinned = transcript.path.with_extension("events.jsonl");
        fs::write(pinned, event_lines(transcript)).unwrap();
    }
    for transcript in &transcripts {
        let pinned = transcript.path.with_extension("events.jsonl");
        let expected =
            fs::read_to_string(&pinned).unwrap_or_else(|err| panic!("{}: {err}", pinned.display()));
        assert_eq!(event_lines(transcript), expected, "{}", transcript.name);
    }
}

/// Asserts the resume property: saving and restoring the adapter at any record boundary, or in
/// the middle of a line, changes nothing it puts out.
///
/// Steps a single base cursor once through the transcript and clones it for each cut so only the
/// suffix after the cut is replayed.
pub fn assert_every_cut_resumes<A: Adapter + Clone, L>(
    transcripts: &[Transcript<L>],
    launch: impl Fn(&L) -> A,
    writes: Writes,
) {
    for transcript in transcripts {
        let uninterrupted = replay(transcript, &launch, writes);
        let check_cut = |mut forked: ReplayCursor<A>, cut: Cut| {
            let prefix_outputs_len = forked.outputs_len;
            let expected_suffix = &uninterrupted[prefix_outputs_len..];
            let mut suffix = Vec::with_capacity(expected_suffix.len());
            let (start, cut_inside) = match cut {
                Cut::After(number) => {
                    save_and_restore(forked.adapter.as_mut().unwrap());
                    (number + 1, false)
                }
                Cut::Inside(number) => (number, true),
            };
            for (offset, record) in transcript.records[start..].iter().enumerate() {
                let context = StepContext {
                    transcript: &transcript.name,
                    cut: Some(cut),
                    record: Some(start + offset),
                };
                forked.step(
                    record,
                    &launch,
                    cut_inside && offset == 0,
                    writes,
                    &context,
                    &mut suffix,
                );
            }
            let context = StepContext {
                transcript: &transcript.name,
                cut: Some(cut),
                record: None,
            };
            forked.finish(&context, writes);
            assert_eq!(suffix, expected_suffix, "{context}");
        };

        let mut cursor = ReplayCursor::new();
        let mut base_outputs = Vec::with_capacity(uninterrupted.len());
        for (number, record) in transcript.records.iter().enumerate() {
            if matches!(record, Record::Stdout(_)) {
                check_cut(cursor.clone(), Cut::Inside(number));
            }
            let context = StepContext {
                transcript: &transcript.name,
                cut: None,
                record: Some(number),
            };
            cursor.step(record, &launch, false, writes, &context, &mut base_outputs);
            check_cut(cursor.clone(), Cut::After(number));
        }
        let context = StepContext {
            transcript: &transcript.name,
            cut: None,
            record: None,
        };
        cursor.finish(&context, writes);
        assert_eq!(base_outputs, uninterrupted, "{context}");
    }
}

pub fn assistant_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

pub fn outcomes(events: &[Event]) -> Vec<TurnOutcome> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::TurnFinished { outcome } => Some(outcome.clone()),
            _ => None,
        })
        .collect()
}

/// The commands whose echo is in each finished Turn.
pub fn echoes_by_turn(events: &[Event]) -> Vec<Vec<&str>> {
    let mut turns = Vec::new();
    let mut open = Vec::new();
    for event in events {
        match &event.kind {
            EventKind::UserMessage {
                command_id: Some(id),
                ..
            } => open.push(id.as_str()),
            EventKind::TurnFinished { .. } => turns.push(std::mem::take(&mut open)),
            _ => {}
        }
    }
    turns
}

/// How each withdrawal ended, by the steer's command.
pub fn withdrawals(events: &[Event]) -> Vec<(&str, WithdrawalOutcome)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::SteerWithdrawalFinished { steer, outcome } => {
                Some((steer.as_str(), *outcome))
            }
            _ => None,
        })
        .collect()
}
