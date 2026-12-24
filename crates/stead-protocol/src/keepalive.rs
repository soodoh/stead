//! Keepalive: how both ends keep an idle connection open, and notice a dead one.
//!
//! The client pings. Once it has sent nothing for [`PING_AFTER`] on an open connection, it
//! sends a [`ping`](crate::request::RequestBody::Ping) request, which the server answers with
//! `pong`. So neither end is ever quiet for much longer than that, and whatever sits between
//! them, such as a proxy, sees traffic.
//!
//! An end that has received nothing for [`DEAD_AFTER`] takes the connection for dead and closes
//! it. The client then reconnects, resumes its subscriptions and re-sends its unanswered
//! requests, as after any other drop.
//!
//! - Any bytes count, not only `pong` or a whole frame, since a large frame can take long to
//!   arrive.
//! - It covers the handshake too: a connection on which nothing arrives at all is dead.
//! - The time is monotonic, so that a change of the system's clock ends no connection.
//! - A long frame that is still going out counts too, on the client: the server has nothing to
//!   answer until it has all of it.
//! - While the server isn't reading, because the session
//!   [accepts no frames](crate::server::ServerSession::accepts_frames), it can't hear the
//!   client. What counts then is that the client still takes what it is sent.
//!
//! The sessions have no clock, so whoever runs one does this: Steady core for the server's, and
//! `stead-client` for the client's.

use std::time::Duration;

/// How long the client sends nothing before it pings: 15 seconds.
pub const PING_AFTER: Duration = Duration::from_secs(15);

/// How long either end receives nothing before it closes the connection: 45 seconds, which is
/// three pings.
pub const DEAD_AFTER: Duration = Duration::from_secs(45);
