//! Launching a Thread's Harness in a holder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use stead_harness::launch::{HeadlessSession, StateFile};
use stead_harness::{Adapter, ClaudeAdapter, LaunchError, LaunchSpec, NativeSessionId};
use stead_holder::client::{HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::thread_log::ThreadId;

use super::Context;
use super::ingest::{self, ProcessEnd};
use super::runner::{Error, Process};
use crate::database::harness_sessions::{self, SessionProcess};
use crate::database::holders::{self, Holder, HolderKind, HolderState};
use crate::database::{outbox, threads};
use crate::random;

/// Starts a process for a Thread's current Harness session: a new session until the Harness
/// has started a Turn in it, and from then on a resumed one.
///
/// It returns `None` when the process can't be started. The messages that were waiting for it
/// have then failed. An `Err` means Steady couldn't tell or record what happened.
pub fn launch(context: &Context, thread_id: &ThreadId) -> Result<Option<Process>, Error> {
    // To the next Steady, a holder that is registered but not started yet would be lost.
    let _launching = context.upgrader.hold_off();
    let database = &context.database;
    let (cwd, session) = database.read(|connection| {
        Ok((
            threads::cwd(connection, thread_id)?,
            harness_sessions::current(connection, thread_id)?,
        ))
    })?;
    let (native_id, session) = match session.native_id {
        Some(session_id) if session.resumable => {
            (session_id.clone(), HeadlessSession::Resume { session_id })
        }
        // The Harness may have kept the id of a session it never started a Turn in, and
        // would refuse to start another with it.
        _ => {
            let session_id = NativeSessionId::new(random::uuid()?.to_string());
            let session = HeadlessSession::New {
                session_id: Some(session_id.clone()),
            };
            (session_id, session)
        }
    };

    let now = (context.clock)();
    let holder_id = HolderId::new(random::ulid(now)?.to_string())?;
    let paths = HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id);
    let mut process = Process {
        holder_id: holder_id.clone(),
        socket: paths.socket.clone(),
        adapter: ClaudeAdapter::new(native_id.clone()),
        cursor: 0,
    };
    let request = (context.launch_profile)(PathBuf::from(cwd), session)
        .with_state_dir(context.paths.state.clone());
    let spawn = process
        .adapter
        .headless_launch_spec(&request)
        .map_err(Error::from)
        .and_then(|mut launch| {
            for file in std::mem::take(&mut launch.state_files) {
                stage(&context.paths.state, &file)?;
            }
            Ok(spawn_spec(launch)?)
        });

    // What the adapter opens with is in the outbox before the holder exists, so whichever
    // Steady connects to the holder sends it.
    let opening = process.digest(Vec::new(), Vec::new(), now)?;
    let holder = Holder {
        id: holder_id.clone(),
        kind: HolderKind::Pipe,
        thread_id: thread_id.clone(),
        paths: paths.clone(),
        pid: None,
        protocol_version: None,
        state: HolderState::Spawning,
        cursor: 0,
    };
    database.write({
        let thread_id = thread_id.clone();
        let session_process = SessionProcess {
            holder_id: holder_id.clone(),
            adapter_state: opening.adapter_state,
        };
        move |tx| {
            holders::insert(tx, &holder)?;
            harness_sessions::start_process(tx, &thread_id, &native_id, &session_process)?;
            for input in &opening.inputs {
                outbox::record_input(tx, &thread_id, input)?;
            }
            Ok(())
        }
    })?;

    let spawned = spawn.and_then(|spawn| {
        let steady = &context.steady_binary;
        let request = HolderSpawnRequest::new(steady, holder_id.clone(), paths, spawn);
        Ok(spawn_detached(&request)?)
    });
    match spawned {
        Ok(spawned) => {
            tracing::info!(%thread_id, %holder_id, pid = spawned.pid, "started a Harness");
            database.write(move |tx| holders::started(tx, &holder_id, spawned.pid))?;
            Ok(Some(process))
        }
        Err(error) => {
            tracing::error!(%thread_id, %error, "cannot start a Harness");
            ingest::end_process(context, thread_id, holder_id, ProcessEnd::NeverStarted)?;
            Ok(None)
        }
    }
}

/// Writes a file of Stead's own into Steady's state directory. A Harness that runs already may be
/// reading the one that is there, so it is replaced as a whole, and only when it has changed.
fn stage(state_dir: &Path, file: &StateFile) -> io::Result<()> {
    let path = state_dir.join(&file.relative_path);
    if fs::read(&path).is_ok_and(|current| current == file.contents.as_bytes()) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Several Threads can launch at once.
    let mut unfinished = path.clone().into_os_string();
    unfinished.push(format!(".{}", random::uuid()?));
    fs::write(&unfinished, &file.contents)?;
    fs::rename(&unfinished, &path)
}

/// The holder's form of an adapter's launch spec.
fn spawn_spec(launch: LaunchSpec) -> Result<SpawnSpec, LaunchError> {
    let LaunchSpec {
        binary,
        args,
        env,
        cwd,
        home_files,
        // Written already.
        state_files: _,
    } = launch;
    if !home_files.is_empty() {
        // No adapter asks for any yet, and leaving them out would start a Harness that is
        // set up wrong.
        return Err(LaunchError::Unsupported(
            "writing files into the profile's home directory".to_owned(),
        ));
    }
    let mut spawn = SpawnSpec::new(binary, cwd).args(args);
    spawn.env = env;
    Ok(spawn)
}

#[cfg(test)]
mod tests {
    use stead_harness::HomeFile;

    use super::*;

    #[test]
    fn a_holder_runs_exactly_what_the_adapter_asked_for() {
        let mut launch = LaunchSpec::new("claude", "/repo");
        launch.args = vec!["-p".to_owned(), "--verbose".to_owned()];
        launch
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), "/home/claude".to_owned());
        assert_eq!(
            spawn_spec(launch),
            Ok(SpawnSpec::new("claude", "/repo")
                .args(["-p", "--verbose"])
                .env("CLAUDE_CONFIG_DIR", "/home/claude"))
        );
    }

    #[test]
    fn a_state_file_is_written_once_and_replaced_when_it_changes() {
        let state = std::env::temp_dir().join(format!("stead-stage-{}", random::uuid().unwrap()));
        let mut file = StateFile {
            relative_path: "pi/stead.ts".into(),
            contents: "one".to_owned(),
        };
        let path = state.join("pi/stead.ts");
        let read = || fs::read_to_string(&path).unwrap();

        stage(&state, &file).unwrap();
        assert_eq!(read(), "one");
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        stage(&state, &file).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), written);
        file.contents = "two".to_owned();
        stage(&state, &file).unwrap();
        assert_eq!(read(), "two");
        let files = fs::read_dir(state.join("pi")).unwrap();
        assert_eq!(files.count(), 1, "it left something behind");

        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn a_launch_that_needs_files_written_is_refused_rather_than_started_without_them() {
        let mut launch = LaunchSpec::new("agy", "/repo");
        launch
            .home_files
            .push(HomeFile::utf8("settings.json", "{}"));
        assert!(spawn_spec(launch).is_err());
    }
}
