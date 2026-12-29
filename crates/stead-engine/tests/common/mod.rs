//! A Steady for tests: the engine on the in-memory host, and small workflows for it to run.
#![allow(dead_code, reason = "each test binary uses its own part")]

use std::fs;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use serde_json::Value;
use stead_engine::{
    CallRecord, Engine, ExecOutput, JournalStore, LoadedFolder, MemoryHost, NewRun, Run, RunId,
    StoreEntry, TimerTarget, VersionSource, WorkflowHost, load_folder,
};
use tempfile::tempdir;

/// A Steady that can be restarted: the host's journal stays, and the engine goes.
pub struct Steady {
    pub host: Rc<MemoryHost>,
    pub engine: Engine<MemoryHost>,
}

impl Steady {
    pub fn new() -> Self {
        let host = Rc::new(MemoryHost::new());
        host.script_exec(|request| async move { Ok(printed(&request.args.join(" "))) });
        let engine = Engine::new(Rc::clone(&host));
        Self { host, engine }
    }

    pub fn restart(&mut self) {
        self.engine = Engine::new(Rc::clone(&self.host));
    }

    /// Starts a Run of the workflow named "example" in `folder`.
    pub async fn start(&self, folder: &LoadedFolder, payload: Value) -> RunId {
        self.host.set_workflows(folder.clone());
        let new = NewRun {
            id: RunId::new("run-1"),
            workflow: "example".to_owned(),
            key: Some("issue-7".to_owned()),
            payload,
            subject: None,
        };
        self.engine.start(new).await.unwrap()
    }

    /// Drives a Run until its code can only wait for a program, then drops its live context.
    pub fn crash_while_waiting(&mut self, id: &RunId) {
        {
            let mut drive = pin!(self.engine.drive(id));
            assert_waits(drive.as_mut());
        }
        self.restart();
    }

    /// Moves a Run to the version of its workflow in `folder`.
    pub async fn repin(&self, id: &RunId, folder: &LoadedFolder) {
        let entry = folder.entry("example.ts").unwrap();
        let source = VersionSource {
            version: entry.version.clone(),
            entry_path: entry.path.clone(),
            sources: entry.sources.clone(),
        };
        let id = id.clone();
        let moved = self.host.transact(move |tx| {
            tx.put_version(&source)?;
            let mut run = tx.run(&id)?.unwrap();
            run.version = source.version;
            tx.put_run(&run)
        });
        moved.await.unwrap();
    }

    pub async fn run(&self, id: &RunId) -> Run {
        let id = id.clone();
        let run = self.host.transact(move |tx| tx.run(&id)).await;
        run.unwrap().unwrap()
    }

    pub async fn call(&self, id: &RunId, name: &str) -> CallRecord {
        let id = id.clone();
        let calls = self.host.transact(move |tx| tx.calls(&id)).await.unwrap();
        calls.into_iter().find(|call| call.name == name).unwrap()
    }

    pub async fn error(&self, id: &RunId) -> String {
        self.run(id)
            .await
            .error
            .expect("the Run has an error")
            .message
    }

    /// When a paused Run goes on by itself.
    pub async fn resumes_at(&self, id: &RunId) -> Option<i64> {
        let target = TimerTarget::Resume { run: id.clone() };
        let timers = self.host.transact(|tx| tx.due_timers(i64::MAX)).await;
        let mut timers = timers.unwrap().into_iter();
        timers
            .find(|timer| timer.target == target)
            .map(|timer| timer.due_at)
    }

    pub async fn store_entry(&self, key: &'static str) -> Option<StoreEntry> {
        let entry = self.host.transact(move |tx| tx.store_entry(key)).await;
        entry.unwrap()
    }

    /// The arguments of every program that ran.
    pub fn printed(&self) -> Vec<String> {
        let execs = self.host.execs();
        execs.into_iter().map(|exec| exec.args.join(" ")).collect()
    }
}

pub fn printed(text: &str) -> ExecOutput {
    ExecOutput {
        code: Some(0),
        stdout: text.to_owned(),
        ..ExecOutput::default()
    }
}

/// Stays pending for `count` polls, like a program that takes a while.
pub async fn polls(mut count: u32) {
    std::future::poll_fn(|cx| {
        if count == 0 {
            return Poll::Ready(());
        }
        count -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Loads a workflow named "example" from the body of `workflow()`'s third argument.
pub async fn load_body(body: &str) -> LoadedFolder {
    load(&format!(
        r#"import {{ workflow, step, exec, s }} from "stead";
export default workflow("example", {{}}, async (payload: any, run: any) => {{
{body}
}});"#
    ))
    .await
}

pub async fn load(source: &str) -> LoadedFolder {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("example.ts"), source).unwrap();
    load_folder(dir.path()).await.unwrap()
}

/// Polls a drive once, which has to leave it waiting.
pub fn assert_waits<F: Future<Output: std::fmt::Debug>>(drive: Pin<&mut F>) {
    let polled = drive.poll(&mut Context::from_waker(Waker::noop()));
    assert!(matches!(polled, Poll::Pending), "{polled:?}");
}
