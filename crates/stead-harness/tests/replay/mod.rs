//! Replays a transcript of a Harness's wire through an adapter's public API, saving and
//! restoring the adapter on the way.
//!
//! A transcript has one record per line:
//!
//! - `{"launch":…}`: a new process, which starts or resumes a session;
//! - `{"command":…}`: a command from Steady;
//! - `{"stdin":…}`: a line the adapter wrote;
//! - `{"stdout":…}`: a line the Harness wrote;
//! - `{"eof":true}`: the end of the Harness's stdout.

use std::collections::{BTreeSet, VecDeque};

use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream, StateBlob};
use stead_harness::command::Command;
use stead_harness::event::Event;

pub enum Record {
    /// What the record holds, as JSON.
    Launch(String),
    Command(Command),
    /// The exact bytes of the line, newline included.
    Stdin(Vec<u8>),
    Stdout(Vec<u8>),
    Eof,
}

/// Reads a transcript without reserializing what its records hold, so the bytes stay as
/// recorded.
pub fn records(transcript: &str) -> Vec<Record> {
    transcript.lines().map(record).collect()
}

fn record(line: &str) -> Record {
    let (kind, value) = line
        .strip_prefix("{\"")
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|rest| rest.split_once("\":"))
        .unwrap_or_else(|| panic!("not a record: {line}"));
    let bytes = || format!("{value}\n").into_bytes();
    match kind {
        "launch" => Record::Launch(value.to_owned()),
        "command" => Record::Command(serde_json::from_str(value).unwrap()),
        "stdin" => Record::Stdin(bytes()),
        "stdout" => Record::Stdout(bytes()),
        "eof" => Record::Eof,
        other => panic!("unknown record {other:?}"),
    }
}

/// Where a replay saves the adapter's state and carries on from the saved copy.
#[derive(Debug, Clone, Copy)]
pub enum Cut {
    /// After this record, with its outputs drained, as when Steady commits.
    After(usize),
    /// Halfway through this record's line, as when a read ends there.
    Inside(usize),
}

fn save_and_restore<A: Adapter>(adapter: &mut A) {
    let bytes = adapter.save_state().unwrap().to_bytes().unwrap();
    *adapter = A::restore_state(&StateBlob::from_bytes(&bytes).unwrap()).unwrap();
}

/// Replays a transcript, asserting that the adapter writes exactly the recorded stdin bytes,
/// each at its place, and every command once. Returns everything it put out.
///
/// `launch` makes the adapter for a launch record.
pub fn replay<A: Adapter>(
    name: &str,
    records: &[Record],
    launch: impl Fn(&str) -> A,
    cut: Option<Cut>,
) -> Vec<AdapterOutput> {
    let context = format!("{name} cut {cut:?}");
    let mut adapter: Option<A> = None;
    let mut outputs = Vec::new();
    // Writes the transcript hasn't shown yet.
    let mut unwritten = VecDeque::new();
    // Commands the adapter hasn't written yet. It can hold them back.
    let mut commands = BTreeSet::new();
    for (number, record) in records.iter().enumerate() {
        let context = format!("{context}, record {}", number + 1);
        if let Record::Stdin(recorded) = record {
            let write = unwritten
                .pop_front()
                .unwrap_or_else(|| panic!("{context}: the adapter wrote nothing"));
            let AdapterOutput::WriteBytes(write) = write else {
                unreachable!("only writes are queued");
            };
            assert_eq!(
                String::from_utf8_lossy(&write.bytes),
                String::from_utf8_lossy(recorded),
                "{context}"
            );
            if let Some(id) = write.command_id {
                assert!(commands.remove(&id), "{context}: {id} isn't due");
            }
        } else {
            assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
            match record {
                Record::Launch(value) => adapter = Some(launch(value)),
                Record::Command(command) => {
                    commands.insert(command.id.clone());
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
            unwritten.extend(
                drained
                    .iter()
                    .filter(|output| matches!(output, AdapterOutput::WriteBytes(_)))
                    .cloned(),
            );
            outputs.extend(drained);
        }
        if matches!(cut, Some(Cut::After(at)) if at == number) {
            save_and_restore(adapter.as_mut().unwrap());
        }
    }
    assert!(unwritten.is_empty(), "{context}: unrecorded {unwritten:?}");
    assert!(commands.is_empty(), "{context}: never wrote {commands:?}");
    outputs
}

/// Asserts that saving and restoring the adapter changes nothing, after every record and
/// halfway through every line the Harness wrote.
pub fn assert_resumes_anywhere<A: Adapter>(
    name: &str,
    records: &[Record],
    launch: impl Fn(&str) -> A,
) {
    let uninterrupted = replay(name, records, &launch, None);
    for (number, record) in records.iter().enumerate() {
        let mut cuts = vec![Cut::After(number)];
        if matches!(record, Record::Stdout(_)) {
            cuts.push(Cut::Inside(number));
        }
        for cut in cuts {
            assert_eq!(
                replay(name, records, &launch, Some(cut)),
                uninterrupted,
                "{name} cut {cut:?}"
            );
        }
    }
}

pub fn events(outputs: &[AdapterOutput]) -> Vec<Event> {
    outputs
        .iter()
        .filter_map(|output| match output {
            AdapterOutput::Event { event } => Some(event.clone()),
            _ => None,
        })
        .collect()
}
