//! What a session owes for the requests that Steady core begins and answers later. The conformance
//! fixtures cover how the answers reach the client.

mod common;

use common::{Steady, drain, open_session, request, send};
use stead_protocol::ControlFrame;
use stead_protocol::codec::Frame;
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::server::{DEFAULT_OUTBOUND_QUEUE_BYTES, Output};

fn a_slow_request(id: u64) -> ControlFrame {
    ControlFrame::Request(Request {
        id,
        client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
        body: RequestBody::ProjectClone {
            source: "soodoh/stead".to_owned(),
            destination: None,
            title: None,
        },
    })
}

fn response(id: u64, body: ResponseBody) -> Output {
    let outcome = Outcome::Result(body);
    Output::Send(Frame::Control(ControlFrame::Response(Response {
        id,
        outcome,
    })))
}

#[test]
fn later_requests_are_answered_while_a_begun_one_is_under_way() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    send(&mut session, a_slow_request(7));
    assert_eq!(*steady.begun.borrow(), [7]);
    assert_eq!(drain(&mut session), []);
    assert!(session.owes_answers());

    request(&mut session, 8, RequestBody::Ping);
    assert_eq!(drain(&mut session), [response(8, ResponseBody::Pong)]);

    session.answer_later(7, Outcome::Result(ResponseBody::ProjectRemoved));
    assert_eq!(
        drain(&mut session),
        [response(7, ResponseBody::ProjectRemoved)]
    );
    assert!(!session.owes_answers());
}

#[test]
fn only_a_request_that_is_under_way_is_answered() {
    let mut session = open_session(Steady::default(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    send(&mut session, a_slow_request(7));
    let removed = || Outcome::Result(ResponseBody::ProjectRemoved);
    session.answer_later(8, removed());
    assert_eq!(drain(&mut session), []);
    assert!(session.owes_answers());

    session.answer_later(7, removed());
    drain(&mut session);
    session.answer_later(7, removed());
    assert_eq!(drain(&mut session), []);
}

#[test]
fn a_begun_request_is_not_answered_once_the_session_has_closed() {
    let mut session = open_session(Steady::default(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    send(&mut session, a_slow_request(7));
    // The client may only send requests now, so this closes the connection.
    send(
        &mut session,
        ControlFrame::Response(Response {
            id: 1,
            outcome: Outcome::Result(ResponseBody::Pong),
        }),
    );
    drain(&mut session);
    assert!(!session.owes_answers());

    session.answer_later(7, Outcome::Result(ResponseBody::ProjectRemoved));
    assert_eq!(drain(&mut session), []);
}

#[test]
fn a_request_that_changes_nothing_can_be_answered_later_too() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    request(&mut session, 7, RequestBody::HarnessList);
    assert_eq!(*steady.begun.borrow(), [7]);
    request(&mut session, 8, RequestBody::Ping);
    assert_eq!(drain(&mut session), [response(8, ResponseBody::Pong)]);

    let list = || ResponseBody::HarnessList {
        harnesses: Vec::new(),
    };
    session.answer_later(7, Outcome::Result(list()));
    assert_eq!(drain(&mut session), [response(7, list())]);
}
