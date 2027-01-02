//! The responses to what a client says it is viewing.

use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};

/// Whether `event` is a response to a connection-scoped `view_activity` or `view_close` request,
/// including `unknown_request` from a fake Steady that has no responder for them.
pub fn is_view_response(event: &ClientEvent) -> bool {
    match event {
        ClientEvent::Response {
            outcome: Outcome::Result(ResponseBody::ViewActivityNoted | ResponseBody::ViewClosed),
            ..
        } => true,
        ClientEvent::Response {
            outcome: Outcome::Error(error),
            ..
        } if error.code == ErrorCode::UnknownRequest
            && (error.message.contains("ViewActivity") || error.message.contains("ViewClose")) =>
        {
            true
        }
        _ => false,
    }
}
