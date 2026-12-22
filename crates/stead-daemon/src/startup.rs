//! Startup is recovery: every start, after a clean stop, a crash or an upgrade, runs the
//! same phases in the same order before Steady accepts a connection.

use std::io;

/// One step of the recovery start, in the order [`run`] takes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Open the database and run its migrations.
    Database,
    /// Load `steady.toml`.
    Settings,
    /// Reconnect to every holder in the registry and drain its spool.
    Holders,
    /// Resume Threads and timers.
    Resume,
    /// Start accepting connections.
    Accept,
}

impl Phase {
    /// Every phase, in order.
    pub const ALL: [Phase; 5] = [
        Phase::Database,
        Phase::Settings,
        Phase::Holders,
        Phase::Resume,
        Phase::Accept,
    ];

    /// The phase's name in the log.
    pub fn name(self) -> &'static str {
        match self {
            Phase::Database => "database",
            Phase::Settings => "settings",
            Phase::Holders => "holders",
            Phase::Resume => "resume",
            Phase::Accept => "accept",
        }
    }
}

/// What each recovery phase does. The phases before [`Recovery::accept`] default to doing
/// nothing until the pieces that fill them land.
pub trait Recovery {
    /// Opens the database and runs its migrations.
    fn open_database(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Loads `steady.toml`.
    fn load_settings(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Reconnects to every holder in the registry and drains its spool.
    fn recover_holders(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Resumes Threads and timers.
    fn resume(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Starts accepting connections. It normally runs until Steady exits.
    fn accept(&mut self) -> io::Result<()>;
}

/// Runs every phase in order, logging each as it starts, and stops at the first that fails.
pub fn run(recovery: &mut impl Recovery) -> io::Result<()> {
    for phase in Phase::ALL {
        tracing::info!(phase = phase.name(), "recovery phase");
        let result = match phase {
            Phase::Database => recovery.open_database(),
            Phase::Settings => recovery.load_settings(),
            Phase::Holders => recovery.recover_holders(),
            Phase::Resume => recovery.resume(),
            Phase::Accept => recovery.accept(),
        };
        if let Err(error) = result {
            tracing::error!(phase = phase.name(), %error, "recovery phase failed");
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        ran: Vec<Phase>,
        fail: Option<Phase>,
    }

    impl Recorder {
        fn step(&mut self, phase: Phase) -> io::Result<()> {
            self.ran.push(phase);
            if self.fail == Some(phase) {
                return Err(io::Error::other("boom"));
            }
            Ok(())
        }
    }

    impl Recovery for Recorder {
        fn open_database(&mut self) -> io::Result<()> {
            self.step(Phase::Database)
        }
        fn load_settings(&mut self) -> io::Result<()> {
            self.step(Phase::Settings)
        }
        fn recover_holders(&mut self) -> io::Result<()> {
            self.step(Phase::Holders)
        }
        fn resume(&mut self) -> io::Result<()> {
            self.step(Phase::Resume)
        }
        fn accept(&mut self) -> io::Result<()> {
            self.step(Phase::Accept)
        }
    }

    #[test]
    fn the_phases_run_in_order_and_accepting_comes_last() {
        let mut recorder = Recorder::default();
        run(&mut recorder).unwrap();
        assert_eq!(
            recorder.ran,
            [
                Phase::Database,
                Phase::Settings,
                Phase::Holders,
                Phase::Resume,
                Phase::Accept
            ]
        );
    }

    #[test]
    fn a_failed_phase_stops_the_start_before_accepting() {
        let mut recorder = Recorder {
            fail: Some(Phase::Holders),
            ..Recorder::default()
        };
        assert!(run(&mut recorder).is_err());
        assert_eq!(
            recorder.ran,
            [Phase::Database, Phase::Settings, Phase::Holders]
        );
    }
}
