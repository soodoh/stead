//! The server session's bounded queue, where the conformance fixtures can't reach: what a client
//! that reads slowly costs, and who gets the room once it reads again.

mod common;

use common::{Steady, attach, drain, open_session, request, send};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, ProtocolError};
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, Response, ResponseBody,
};
use stead_protocol::server::{Output, ServerSession, TerminalSnapshot};
use stead_protocol::stream::{Stream, SubscriptionId};
use stead_protocol::terminal::TerminalSize;
use stead_protocol::thread_log::{ItemId, ThreadId};

/// Room for a few of [`Steady::grow_log`]'s entries, which take about 300 bytes each.
const LIMIT: usize = 1000;

fn thread(name: &str) -> ThreadId {
    ThreadId::new(name)
}

fn subscribe(session: &mut ServerSession<Steady>, subscription_id: SubscriptionId, name: &str) {
    let stream = Stream::ThreadLog {
        thread_id: thread(name),
        cursor: None,
        tail: None,
    };
    let body = RequestBody::Subscribe {
        subscription_id,
        stream,
    };
    request(session, u64::from(subscription_id), body);
}

/// The seq of the Thread log entry `output` sends, and to which subscription.
fn entry(output: &Output) -> (SubscriptionId, u64) {
    match output {
        Output::Send(Frame::Control(ControlFrame::ThreadLogEntry(entry))) => {
            (entry.subscription_id, entry.cursor.seq)
        }
        other => panic!("not an entry: {other:?}"),
    }
}

#[test]
fn a_client_that_does_not_read_costs_no_reads_and_then_gets_every_entry_once() {
    let steady = Steady::default();
    steady.grow_log(&thread("a"), 0);
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    drain(&mut session);

    steady.grow_log(&thread("a"), 100);
    session.thread_log_changed(&thread("a"));
    let reads = steady.log_reads.get();
    for len in 101..=600 {
        steady.grow_log(&thread("a"), len);
        session.thread_log_changed(&thread("a"));
    }
    assert_eq!(
        steady.log_reads.get(),
        reads,
        "nothing is read for a lagging subscription"
    );

    // The log grows on while the client reads.
    let mut got = Vec::new();
    while let Some(output) = session.poll_output() {
        got.push(entry(&output));
        if got.len() == 300 {
            steady.grow_log(&thread("a"), 700);
            session.thread_log_changed(&thread("a"));
        }
    }
    assert_eq!(got, (1..=700).map(|seq| (1, seq)).collect::<Vec<_>>());
}

/// Only a few entries fit in the queue at a time, and those it had no room for are read again.
#[test]
fn catching_up_reads_little_more_than_it_sends() {
    let steady = Steady::default();
    steady.grow_log(&thread("a"), 0);
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    drain(&mut session);
    steady.grow_log(&thread("a"), 2000);
    session.thread_log_changed(&thread("a"));
    assert_eq!(drain(&mut session).len(), 2000);
    let read = steady.entries_read.get();
    assert!(read < 3 * 2000, "{read}");
}

/// However far behind one subscription is, the others get their turn each time the queue drains.
#[test]
fn subscriptions_that_fell_behind_take_turns() {
    let steady = Steady::default();
    for name in ["a", "b"] {
        steady.grow_log(&thread(name), 0);
    }
    *steady.resync.borrow_mut() = Some(TerminalSnapshot {
        size: TerminalSize::new(80, 24).unwrap(),
        bytes: b"screen".to_vec(),
    });
    let mut session = open_session(steady.clone(), LIMIT);
    attach(&mut session, 10);
    subscribe(&mut session, 2, "a");
    subscribe(&mut session, 3, "b");
    drain(&mut session);
    let view = steady.attached.borrow()[0];

    for name in ["a", "b"] {
        steady.grow_log(&thread(name), 1000);
        session.thread_log_changed(&thread(name));
    }
    session.terminal_output(view, &[b'x'; LIMIT]);

    let first: Vec<Output> = std::iter::from_fn(|| session.poll_output())
        .take(20)
        .collect();
    let has = |wanted: SubscriptionId| {
        first.iter().any(|output| match output {
            Output::Send(Frame::Control(ControlFrame::TerminalResync(resync))) => {
                resync.subscription_id == wanted
            }
            Output::Send(Frame::Control(ControlFrame::ThreadLogEntry(entry))) => {
                entry.subscription_id == wanted
            }
            _ => false,
        })
    };
    assert!(has(1) && has(2) && has(3), "{first:?}");
}

/// Otherwise the client would never get it.
#[test]
fn a_snapshot_over_the_limit_is_sent_once_nothing_else_waits() {
    let steady = Steady::default();
    steady.grow_log(&thread("a"), 50);
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    let outputs = drain(&mut session);
    let [
        Output::Send(Frame::Control(ControlFrame::Response(_))),
        Output::Send(Frame::Control(ControlFrame::ThreadLogSnapshotChunk(chunk))),
        Output::Send(Frame::Control(ControlFrame::ThreadLogSnapshotEnd(end))),
    ] = outputs.as_slice()
    else {
        panic!("expected the answer and a snapshot, not {outputs:?}");
    };
    assert_eq!((chunk.items.len(), end.cursor.seq), (50, 50));
}

/// There is nothing sent yet that a page could join on to. The snapshot replaces what the client
/// holds anyway.
#[test]
fn a_page_asked_for_before_a_waiting_snapshot_is_refused_and_the_snapshot_follows() {
    let steady = Steady::default();
    for name in ["a", "b"] {
        steady.grow_log(&thread(name), 0);
    }
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    drain(&mut session);
    steady.grow_log(&thread("a"), 3);
    session.thread_log_changed(&thread("a"));
    steady.grow_log(&thread("b"), 5);
    subscribe(&mut session, 2, "b");
    let page = RequestBody::ThreadLogPage {
        subscription_id: 2,
        before: ItemId::new("01KCRT0000ITEM000000000005"),
        limit: 5,
    };
    request(&mut session, 3, page);

    let outputs = drain(&mut session);
    let refused = outputs.iter().position(|output| {
        matches!(
            output,
            Output::Send(Frame::Control(ControlFrame::Response(Response {
                id: 3,
                outcome: Outcome::Error(RequestError {
                    code: ErrorCode::UnknownItem,
                    ..
                }),
            })))
        )
    });
    let snapshot = outputs.iter().position(|output| {
        matches!(
            output,
            Output::Send(Frame::Control(ControlFrame::ThreadLogSnapshotEnd(end)))
                if end.subscription_id == 2 && end.cursor.seq == 5
        )
    });
    assert!(refused.is_some() && refused < snapshot, "{outputs:?}");
}

#[test]
fn a_subscription_that_ends_while_behind_gets_nothing_more() {
    let steady = Steady::default();
    steady.grow_log(&thread("a"), 0);
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    drain(&mut session);
    steady.grow_log(&thread("a"), 100);
    session.thread_log_changed(&thread("a"));

    let end = RequestBody::Unsubscribe { subscription_id: 1 };
    request(&mut session, 2, end);
    let outputs = drain(&mut session);
    let (answer, entries) = outputs.split_last().unwrap();
    assert!(
        matches!(
            answer,
            Output::Send(Frame::Control(ControlFrame::Response(response)))
                if response.outcome == Outcome::Result(ResponseBody::Unsubscribed)
        ),
        "{answer:?}"
    );
    assert!(entries.len() < 5, "{entries:?}");
}

/// Answers are never dropped, so the session stops taking requests instead.
#[test]
fn a_client_that_reads_no_answers_is_not_read_from_until_it_does() {
    let mut session = open_session(Steady::default(), LIMIT);
    let mut asked = 0;
    while session.accepts_frames() {
        asked += 1;
        assert!(asked < 100, "the answers never fill the queue");
        request(&mut session, asked, RequestBody::Ping);
    }
    assert!(asked > 1);
    assert!(session.poll_output().is_some());
    assert!(session.accepts_frames());
    assert_eq!(drain(&mut session).len() as u64, asked - 1);
}

/// Entries that wait don't stop the client from interrupting a Turn, for example.
#[test]
fn a_lagging_client_is_still_read_from() {
    let steady = Steady::default();
    steady.grow_log(&thread("a"), 0);
    let mut session = open_session(steady.clone(), LIMIT);
    subscribe(&mut session, 1, "a");
    drain(&mut session);
    steady.grow_log(&thread("a"), 100);
    session.thread_log_changed(&thread("a"));
    assert!(session.accepts_frames());
}

#[test]
fn what_is_not_a_frame_closes_the_connection_with_the_reason() {
    let mut session = open_session(Steady::default(), LIMIT);
    request(&mut session, 1, RequestBody::Ping);
    let error = ProtocolError::EmptyFrame;
    session.handle_broken_frame(&error);
    let outputs = drain(&mut session);
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    assert_eq!(
        outputs[1..],
        [
            Output::Send(Frame::Control(error.closing_frame())),
            Output::Close
        ]
    );
    // The session is over.
    session.handle_broken_frame(&error);
    send(&mut session, ControlFrame::Welcome {});
    assert_eq!(drain(&mut session), []);
}
