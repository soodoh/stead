//! One connection's outbound queue, bounded by the bytes of the frames in it.
//!
//! It knows its limit, and how to drop what is queued for a Terminal. What a subscription does
//! when it has no room is up to the session, by the kind of its stream.

use std::collections::VecDeque;

use super::Output;
use crate::ControlFrame;
use crate::codec::Frame;
use crate::stream::SubscriptionId;

/// The least a frame counts for, however short it is. Keeping one takes about this much, so many
/// tiny ones, such as a Terminal's output byte by byte, can't take far more memory than they
/// count for.
const MIN_COUNTED_LEN: usize = 256;

/// What the session has for its client that Steady core hasn't polled yet, in order.
#[derive(Debug)]
pub(super) struct OutboundQueue {
    limit: usize,
    /// Each output with the bytes it counts for.
    outputs: VecDeque<(Output, usize)>,
    /// The bytes of everything in the queue.
    bytes: usize,
    /// The bytes of the answers in the queue.
    answer_bytes: usize,
}

impl OutboundQueue {
    /// An empty queue for `limit` bytes.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            outputs: VecDeque::new(),
            bytes: 0,
            answer_bytes: 0,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    /// Whether answers alone take the queue over its limit.
    pub(super) fn is_full_of_answers(&self) -> bool {
        self.answer_bytes > self.limit
    }

    /// Queues `frame`, even over the limit.
    pub(super) fn push(&mut self, frame: Frame) {
        let len = counted_len(&frame);
        self.push_counted(frame, len);
    }

    /// Queues all of `frames` if that keeps to the limit, and otherwise none of them. When
    /// nothing else is waiting but answers, it takes them however large they are, because there
    /// will never be more room.
    #[must_use]
    pub(super) fn push_if_room(&mut self, frames: Vec<Frame>) -> bool {
        let lens: Vec<usize> = frames.iter().map(counted_len).collect();
        if self.bytes > self.answer_bytes && self.bytes + lens.iter().sum::<usize>() > self.limit {
            return false;
        }
        for (frame, len) in frames.into_iter().zip(lens) {
            self.push_counted(frame, len);
        }
        true
    }

    /// Queues the end of the connection.
    pub(super) fn close(&mut self) {
        self.outputs.push_back((Output::Close, 0));
    }

    pub(super) fn pop(&mut self) -> Option<Output> {
        let (output, len) = self.outputs.pop_front()?;
        self.bytes -= len;
        if is_answer(&output) {
            self.answer_bytes -= len;
        }
        Some(output)
    }

    /// Drops the snapshots and output queued for the Terminal attached as `subscription_id`. The
    /// answer to its attach stays, because the client can't make sense of a resync before it.
    pub(super) fn drop_terminal_output(&mut self, subscription_id: SubscriptionId) {
        self.outputs.retain(|(output, len)| {
            let dropped = match output {
                Output::Send(Frame::Stream { stream_id, .. }) => *stream_id == subscription_id,
                Output::Send(Frame::Control(ControlFrame::TerminalResync(resync))) => {
                    resync.subscription_id == subscription_id
                }
                Output::Send(Frame::Control(_)) | Output::Close => false,
            };
            if dropped {
                self.bytes -= len;
            }
            !dropped
        });
    }

    fn push_counted(&mut self, frame: Frame, len: usize) {
        let output = Output::Send(frame);
        self.bytes += len;
        if is_answer(&output) {
            self.answer_bytes += len;
        }
        self.outputs.push_back((output, len));
    }
}

/// The bytes `frame` counts for.
fn counted_len(frame: &Frame) -> usize {
    frame.encoded_len().max(MIN_COUNTED_LEN)
}

fn is_answer(output: &Output) -> bool {
    matches!(
        output,
        Output::Send(Frame::Control(ControlFrame::Response(_)))
    )
}
