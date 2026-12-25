//! Replays whole ACP conversations, one per protocol version, in the format that [`replay`]
//! describes. They are written by hand after the protocol's documentation, to have every kind
//! of unfinished business open at some point: requests, held commands, streamed text, tool
//! calls, terminals and usage. Their names there are `v1/conversation` and `v2/conversation`.

#[allow(dead_code)] // It also reads recorded transcripts, which these aren't.
mod replay;

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use stead_harness::acp::AcpAdapter;
use stead_harness::event::{Anchor, EventKind, NativeSessionId};
use stead_harness::launch::HeadlessSession;

use replay::Writes;

#[derive(Deserialize)]
struct Launch {
    cwd: PathBuf,
    /// The session the process resumes, or `None` when it starts one.
    session_id: Option<NativeSessionId>,
    /// The parent session to fork from, when launching a native Fork.
    #[serde(default)]
    fork_from: Option<NativeSessionId>,
    /// Optional anchor for a cursor-based Fork.
    #[serde(default)]
    fork_at: Option<Anchor>,
}

type Transcript = replay::Transcript<Launch>;

fn transcripts() -> Vec<Transcript> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts");
    let transcript = |version: &str| {
        let path = directory.join(format!("acp-{version}.jsonl"));
        let text = fs::read_to_string(&path).unwrap();
        // Stead tells the agent its own version.
        let text = text.replace("$VERSION", env!("CARGO_PKG_VERSION"));
        Transcript::new(version, "conversation", path, &text)
    };
    vec![transcript("v1"), transcript("v2")]
}

fn launch(launch: &Launch) -> AcpAdapter {
    let session = match (&launch.fork_from, &launch.session_id) {
        (Some(parent_session_id), _) => HeadlessSession::Fork {
            parent_session_id: parent_session_id.clone(),
            at: launch.fork_at.clone(),
            session_id: None,
        },
        (None, None) => HeadlessSession::New { session_id: None },
        (None, Some(session_id)) => HeadlessSession::Resume {
            session_id: session_id.clone(),
        },
    };
    AcpAdapter::new(&launch.cwd, session).unwrap()
}

#[test]
fn events_and_wire_bytes_match() {
    replay::assert_pinned_events(transcripts(), launch, Writes::MayBeSilent);
}

#[test]
fn every_record_boundary_resumes_to_the_same_output() {
    replay::assert_every_cut_resumes(&transcripts(), launch, Writes::MayBeSilent);
}

/// Stated apart from the pinned events, so that rewriting them can't quietly drop it.
#[test]
fn the_adapter_recognizes_everything_in_the_transcripts() {
    for transcript in transcripts() {
        for event in replay::replayed_events(&transcript, launch, Writes::MayBeSilent) {
            assert!(
                !matches!(event.kind, EventKind::Unrecognized { .. }),
                "{}: {event:?}",
                transcript.name
            );
        }
    }
}
