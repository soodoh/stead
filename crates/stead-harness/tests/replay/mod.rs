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

    pub fn assert_every_version_has(&self, scenarios: &[&str]) {
        for version in self.versions() {
            for scenario in scenarios {
                let path = self.transcript_path(&version, scenario);
                assert!(path.exists(), "missing {}", path.display());
            }
        }
    }
}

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

/// Replays a transcript, asserting that the adapter writes exactly the recorded stdin lines,
/// each at its place, and returns everything it put out.
fn replay_with<A: Adapter, L>(
    transcript: &Transcript<L>,
    launch: impl Fn(&L) -> A,
    cut: Option<Cut>,
    expected_writes: Writes,
) -> Vec<AdapterOutput> {
    let context = format!("{} cut {cut:?}", transcript.name);
    let mut adapter: Option<A> = None;
    let mut outputs = Vec::new();
    // Lines the transcript hasn't shown yet, with the command that caused each write.
    let mut unwritten: VecDeque<(Option<CommandId>, Vec<u8>)> = VecDeque::new();
    let mut commands: Vec<CommandId> = Vec::new();
    let mut withdrawals: Vec<CommandId> = Vec::new();
    let mut last_command: Option<CommandId> = None;
    for (number, record) in transcript.records.iter().enumerate() {
        let context = format!("{context}, record {}", number + 1);
        if let Record::Stdin(recorded) = record {
            let (writer, line) = unwritten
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
                    last_command.as_ref(),
                    "{context}: write named another command"
                );
            }
        } else {
            assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
            match record {
                Record::Launch(launched) => adapter = Some(launch(launched)),
                Record::Command(command) => {
                    commands.push(command.id.clone());
                    if matches!(command.body, CommandBody::WithdrawSteer { .. }) {
                        withdrawals.push(command.id.clone());
                    }
                    last_command = Some(command.id.clone());
                    adapter.as_mut().unwrap().handle_command(command.clone());
                }
                Record::Stdout(line) => {
                    let adapter = adapter.as_mut().unwrap();
                    let half = match cut {
                        Some(Cut::Inside(at)) if at == number => line.len() / 2,
                        _ => 0,
                    };
                    if half > 0 {
                        adapter.feed_output(OutputStream::Stdout, &line[..half]);
                        save_and_restore(adapter);
                    }
                    adapter.feed_output(OutputStream::Stdout, &line[half..]);
                }
                Record::Eof => adapter
                    .as_mut()
                    .unwrap()
                    .finish_output(OutputStream::Stdout),
                Record::Stdin(_) => unreachable!("handled above"),
            }
            let drained = adapter.as_mut().unwrap().drain_outputs();
            for output in &drained {
                if let AdapterOutput::WriteBytes(write) = output {
                    let lines = write.bytes.split_inclusive(|&byte| byte == b'\n');
                    unwritten.extend(lines.map(|line| (write.command_id.clone(), line.to_vec())));
                }
            }
            outputs.extend(drained);
        }
        if matches!(cut, Some(Cut::After(at)) if at == number) {
            save_and_restore(adapter.as_mut().unwrap());
        }
    }
    assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
    let written: Vec<CommandId> = outputs
        .iter()
        .filter_map(|output| match output {
            AdapterOutput::WriteBytes(write) => write.command_id.clone(),
            _ => None,
        })
        .collect();
    match expected_writes {
        Writes::Every => {
            commands.retain(|id| written.contains(id) || !withdrawals.contains(id));
            assert_eq!(written, commands, "{context}: the commands of the writes");
        }
        Writes::MayBeSilent => {
            let mut remaining = commands.iter();
            for id in &written {
                assert!(
                    remaining.any(|command| command == id),
                    "{context}: unexpected or repeated write for {id:?}"
                );
            }
        }
    }
    outputs
}

/// The events of a transcript replayed without a cut.
pub fn replayed_events<A: Adapter, L>(
    transcript: &Transcript<L>,
    launch: impl Fn(&L) -> A,
    writes: Writes,
) -> Vec<Event> {
    replay_with(transcript, launch, None, writes)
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
pub fn assert_every_cut_resumes<A: Adapter, L>(
    transcripts: &[Transcript<L>],
    launch: impl Fn(&L) -> A,
    writes: Writes,
) {
    for transcript in transcripts {
        let uninterrupted = replay_with(transcript, &launch, None, writes);
        for (number, record) in transcript.records.iter().enumerate() {
            let mut cuts = vec![Cut::After(number)];
            if matches!(record, Record::Stdout(_)) {
                cuts.push(Cut::Inside(number));
            }
            for cut in cuts {
                assert_eq!(
                    replay_with(transcript, &launch, Some(cut), writes),
                    uninterrupted,
                    "{} cut {cut:?}",
                    transcript.name
                );
            }
        }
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
