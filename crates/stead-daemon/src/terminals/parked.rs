//! The Views of a Terminal that has no runner: its holder is gone, or it is being restarted.
//! They see an empty screen until a Restart gives them the new program's.

use stead_protocol::server::{TerminalSnapshot, TerminalViewId};
use stead_protocol::terminal::TerminalSize;

use super::runner::{AttachedView, RunnerCommand};
use crate::connections::{ConnectionId, ViewSink};

/// The attached Views, and the Terminal's last size.
pub(super) struct ParkedViews {
    size: TerminalSize,
    views: Vec<AttachedView>,
}

impl ParkedViews {
    pub(super) fn new(size: TerminalSize, views: Vec<AttachedView>) -> Self {
        Self { size, views }
    }

    pub(super) fn into_views(self) -> Vec<AttachedView> {
        self.views
    }

    /// The size of the View with the latest activity, or the Terminal's last when it has none.
    pub(super) fn latest_size(&self) -> TerminalSize {
        self.views
            .iter()
            .max_by_key(|view| view.last_activity)
            .map_or(self.size, |view| view.size)
    }

    pub(super) fn attach(
        &mut self,
        sink: ViewSink,
        view: TerminalViewId,
        size: TerminalSize,
    ) -> TerminalSnapshot {
        self.views.push(AttachedView {
            conn: sink.connection_id(),
            view,
            sink,
            size,
            last_activity: self.next_activity(),
        });
        self.empty_screen()
    }

    pub(super) fn resize(&mut self, conn: ConnectionId, view: TerminalViewId, size: TerminalSize) {
        let activity = self.next_activity();
        if let Some(found) = self.find(conn, view) {
            found.size = size;
            found.last_activity = activity;
        }
    }

    pub(super) fn resync(
        &mut self,
        conn: ConnectionId,
        view: TerminalViewId,
        renewed: TerminalViewId,
    ) -> Option<TerminalSnapshot> {
        self.find(conn, view)?.view = renewed;
        Some(self.empty_screen())
    }

    pub(super) fn detach(&mut self, conn: ConnectionId, view: TerminalViewId) {
        self.views
            .retain(|it| !(it.conn == conn && it.view == view));
    }

    pub(super) fn connection_closed(&mut self, conn: ConnectionId) {
        self.views.retain(|it| it.conn != conn);
    }

    /// Does what a runner that has ended was still asked to do. What only a runner can do is
    /// dropped, and its sender hears of that because the reply's channel closes.
    pub(super) fn apply(&mut self, command: RunnerCommand) {
        match command {
            RunnerCommand::Attach {
                sink,
                view,
                size,
                reply,
            } => {
                let _ = reply.send(Ok(self.attach(sink, view, size)));
            }
            RunnerCommand::ResizeView { conn, view, size } => self.resize(conn, view, size),
            RunnerCommand::ResyncView {
                conn,
                old_view,
                renewed,
                reply,
            } => {
                let _ = reply.send(self.resync(conn, old_view, renewed));
            }
            RunnerCommand::Detach { conn, view } => self.detach(conn, view),
            #[cfg(feature = "test-support")]
            RunnerCommand::Sync { .. } => {}
            RunnerCommand::ConnectionClosed { conn } => self.connection_closed(conn),
            RunnerCommand::Input { .. }
            | RunnerCommand::SetPalette(_)
            | RunnerCommand::Close { .. }
            | RunnerCommand::ParkForRestart { .. }
            | RunnerCommand::Stop => {}
        }
    }

    fn empty_screen(&self) -> TerminalSnapshot {
        TerminalSnapshot {
            size: self.size,
            bytes: Vec::new(),
        }
    }

    fn next_activity(&self) -> u64 {
        let latest = self.views.iter().map(|view| view.last_activity).max();
        latest.unwrap_or(0) + 1
    }

    fn find(&mut self, conn: ConnectionId, view: TerminalViewId) -> Option<&mut AttachedView> {
        self.views
            .iter_mut()
            .find(|it| it.conn == conn && it.view == view)
    }
}
