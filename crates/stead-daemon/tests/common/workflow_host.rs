//! A `WorkflowHost` on Steady's database, for the tests that run Workflows with a real engine.
#![allow(dead_code, reason = "each test binary uses only some of these helpers")]

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use stead_daemon::database::{Database, WriteTx, workflows};
use stead_daemon::settings::sections::Workflows as WorkflowsConfig;
use stead_engine::{
    Engine, ExecOutput, ExecRequest, HostError, LoadedFolder, RunId, RunState, TimeZone,
    TimerTarget, WorkflowHost,
};

type ExecFuture = Pin<Box<dyn Future<Output = Result<ExecOutput, HostError>>>>;
type ExecScript = Box<dyn Fn(ExecRequest) -> ExecFuture>;

/// A `WorkflowHost` backed by Steady's real SQLite `Database` (`type Tx<'t> = WriteTx<'t>`),
/// running `Database::write` off the async thread via `spawn_blocking`.
pub struct SqliteHost {
    pub db: Arc<Database>,
    pub now: Cell<i64>,
    pub time_zone: RefCell<TimeZone>,
    pub random: Cell<u64>,
    pub sleepers: RefCell<Vec<Waker>>,
    pub workflows: RefCell<Arc<LoadedFolder>>,
    pub resume_after: RefCell<Vec<Duration>>,
    pub next_run: Cell<u32>,
    pub tx_count: Cell<u64>,
    pub woken: RefCell<Vec<RunId>>,
    pub exec: RefCell<ExecScript>,
    pub execs: RefCell<Vec<ExecRequest>>,
}

impl SqliteHost {
    pub fn new(db: impl Into<Arc<Database>>, now: i64, folder: LoadedFolder) -> Self {
        Self {
            db: db.into(),
            now: Cell::new(now),
            time_zone: RefCell::new(TimeZone::UTC),
            random: Cell::new(0),
            sleepers: RefCell::default(),
            workflows: RefCell::new(Arc::new(folder)),
            resume_after: RefCell::new(
                WorkflowsConfig::default()
                    .resume_after
                    .into_iter()
                    .map(|span| span.0)
                    .collect(),
            ),
            next_run: Cell::new(0),
            tx_count: Cell::new(0),
            woken: RefCell::default(),
            exec: RefCell::new(Box::new(|request| {
                let text = request.args.join(" ");
                Box::pin(async move {
                    Ok(ExecOutput {
                        code: Some(0),
                        stdout: text,
                        ..ExecOutput::default()
                    })
                })
            })),
            execs: RefCell::default(),
        }
    }

    pub fn advance(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("test duration fits i64");
        self.now.set(self.now.get() + millis);
        for waker in self.sleepers.take() {
            waker.wake();
        }
    }

    pub fn set_resume_after(&self, waits: Vec<Duration>) {
        *self.resume_after.borrow_mut() = waits;
    }

    pub fn take_woken(&self) -> Vec<RunId> {
        self.woken.take()
    }

    pub fn script_exec<F>(&self, script: impl Fn(ExecRequest) -> F + 'static)
    where
        F: Future<Output = Result<ExecOutput, HostError>> + 'static,
    {
        *self.exec.borrow_mut() = Box::new(move |request| Box::pin(script(request)));
    }

    pub fn execs(&self) -> Vec<ExecRequest> {
        self.execs.borrow().clone()
    }
}

impl WorkflowHost for SqliteHost {
    type JournalError = rusqlite::Error;
    type Tx<'t> = WriteTx<'t>;

    async fn transact<T: Send + 'static>(
        &self,
        work: impl for<'t> FnOnce(&mut WriteTx<'t>) -> Result<T, rusqlite::Error> + Send + 'static,
    ) -> Result<T, rusqlite::Error> {
        let db = Arc::clone(&self.db);
        let result = tokio::task::spawn_blocking(move || db.write(work))
            .await
            .expect("sqlite writer task did not panic");
        self.tx_count.set(self.tx_count.get() + 1);
        result
    }

    fn now(&self) -> i64 {
        self.now.get()
    }

    fn time_zone(&self) -> TimeZone {
        self.time_zone.borrow().clone()
    }

    async fn sleep_until(&self, due: i64) {
        poll_fn(|cx| {
            if self.now.get() >= due {
                return Poll::Ready(());
            }
            self.sleepers.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    fn random(&self) -> f64 {
        let state = self.random.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.random.set(state);
        let mut bits = state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 11) as f64 / (1_u64 << 53) as f64
    }

    fn workflows(&self) -> Arc<LoadedFolder> {
        Arc::clone(&self.workflows.borrow())
    }

    fn resume_after(&self) -> Vec<Duration> {
        self.resume_after.borrow().clone()
    }

    fn new_run_id(&self) -> RunId {
        let n = self.next_run.get() + 1;
        self.next_run.set(n);
        RunId::new(format!("auto-{n}"))
    }

    fn wake(&self, run: &RunId) {
        self.woken.borrow_mut().push(run.clone());
    }

    async fn stop_agents(&self, _run: &RunId) -> Result<(), HostError> {
        Ok(())
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError> {
        self.execs.borrow_mut().push(request.clone());
        let fut = (self.exec.borrow())(request);
        fut.await
    }
}

/// Drives `id` until `ready` observes the expected committed SQLite state, then drops the live
/// drive future so the caller can close and reopen the database or advance the clock.
pub async fn drive_until(
    host: &SqliteHost,
    engine: &Engine<SqliteHost>,
    id: &RunId,
    mut ready: impl FnMut(&rusqlite::Connection) -> rusqlite::Result<bool>,
) {
    let mut drive = pin!(engine.drive(id));
    poll_fn(|cx| {
        match drive.as_mut().poll(cx) {
            Poll::Ready(result) => panic!("expected Run `{id}` to keep waiting, got {result:?}"),
            Poll::Pending => {}
        }
        if host.db.read(&mut ready).unwrap() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Drives `id` until a durable `TimerTarget::Call` for `call` is committed in SQLite and the Run
/// is in `RunState::Waiting`.
pub async fn drive_until_call_timer(
    host: &SqliteHost,
    engine: &Engine<SqliteHost>,
    id: &RunId,
    call: &str,
) {
    let target = TimerTarget::Call {
        run: id.clone(),
        call: call.to_owned(),
    };
    drive_until(host, engine, id, move |conn| {
        let waiting = workflows::run(conn, id)?.is_some_and(|r| r.state == RunState::Waiting);
        let armed = workflows::due_timers(conn, i64::MAX)?
            .iter()
            .any(|t| t.target == target);
        Ok(waiting && armed)
    })
    .await;
}
