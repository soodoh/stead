//! One Run's live JavaScript context, which the engine advances one event at a time.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use rquickjs::function::Func;
use rquickjs::{Ctx, Function, Object, Persistent, Value};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};

use super::{
    EngineError, EvalCtx, JsError, ModuleHost, Realm, default_workflows, evaluate_entry,
    extract_resume_after, install_stead_module, map_job_error,
};
use crate::console::ConsoleLevel;
use crate::definition::DefinitionError;
use crate::duration::parse_duration;
use crate::host::ExecRequest;
use crate::journal::{CallKind, CallOutcome, ClockSource, MetadataChange};
use crate::run::{RunEnd, RunId, RunOutcome, RunSubject, RunsFilter};
use crate::writes::EntryVersion;

/// Why a host call failed, sent back to the Run's JS code.
pub(crate) enum HostCallError {
    /// A plain `Error` with this message.
    Message(String),
    /// A Run of `workflow` with `key` was deleted, so `start()` rejects with `DeletedKeyError`.
    DeletedKey { workflow: String, key: String },
}

/// Something for a Run's code to react to.
pub(crate) enum Event {
    /// Calls the Workflow's body.
    StartBody {
        payload: JsonValue,
        id: RunId,
        key: Option<String>,
    },
    /// Calls the Workflow's `onEnd`. The body can't have run in the same context.
    StartOnEnd {
        payload: JsonValue,
        id: RunId,
        end: RunEnd,
        names_of_body: Vec<String>,
    },
    /// Calls a Step's function, for its first attempt or another one.
    StartStep { name: String },
    /// Ends an attempt of a Step whose function will run once more.
    GiveUpAttempt { name: String },
    /// Runs a `within(pool, …)` body once its place is acquired (or replayed).
    StartPool { name: String },
    /// Resolves or rejects a `within(pool, …)` call once its place has been released.
    FinishPool { name: String },
    /// Ends a durable call.
    SettleCall { name: String, outcome: CallOutcome },
    /// Ends a host call.
    SettleHostCall {
        id: u32,
        result: Result<Option<JsonValue>, HostCallError>,
    },
}

/// Something a Run's code did that the engine has to act on.
pub(crate) enum Request {
    /// It made a durable call. Its name is new in this Run.
    Call {
        name: String,
        spec: CallSpec,
        /// Enclosing `within` Pool names active when this call was made, outer to inner.
        pools: Vec<String>,
    },
    /// It made a host call from a Step or `onEnd`.
    HostCall {
        id: u32,
        step: Option<String>,
        call: HostCall,
    },
    /// It updated the Run's title, tags or subject.
    SetMetadata {
        id: u32,
        step: Option<String>,
        after: Option<String>,
        change: MetadataChange,
    },
    /// A Step's function ended.
    StepEnded {
        name: String,
        result: Result<Option<JsonValue>, Thrown>,
    },
    /// A `within(pool, …)` function ended.
    PoolEnded { name: String, error: Option<Thrown> },
    /// The body called `stop` or `skip`.
    EndBody(RunEnd),
    /// The body, or `onEnd`, ended.
    CodeEnded(Result<Option<JsonValue>, Thrown>),
}

/// What kind of durable call the workflow made, with its options.
#[derive(Clone, Copy)]
pub(crate) enum CallSpec {
    Step { retry: Option<RetryPolicy> },
    StepTry { retry: Option<RetryPolicy> },
    Sleep { duration: Duration },
    Pool { limit: u32 },
}

impl CallSpec {
    pub(crate) fn kind(self) -> CallKind {
        match self {
            Self::Step { .. } => CallKind::Step,
            Self::StepTry { .. } => CallKind::StepTry,
            Self::Sleep { .. } => CallKind::Sleep,
            Self::Pool { .. } => CallKind::Pool,
        }
    }

    pub(crate) fn retry(self) -> Option<RetryPolicy> {
        match self {
            Self::Step { retry } | Self::StepTry { retry } => retry,
            Self::Sleep { .. } | Self::Pool { .. } => None,
        }
    }
}

/// How often a failed Step tries again.
#[derive(Clone, Copy, Deserialize)]
pub(crate) struct RetryPolicy {
    /// How many attempts may follow the first.
    pub(crate) times: u32,
    /// The wait before the first of them, in milliseconds.
    backoff: u64,
}

impl RetryPolicy {
    /// The wait after this many failed attempts, which doubles each time.
    pub(crate) fn wait(self, failed: u32) -> Duration {
        let factor = 2_u64.saturating_pow(failed.saturating_sub(1));
        Duration::from_millis(self.backoff.saturating_mul(factor))
    }
}

/// An error that the body, `onEnd` or a Step's function threw.
#[derive(Clone)]
pub(crate) struct Thrown {
    pub(crate) error: JsError,
    /// The durable calls that threw it, or an error that it was made from with `cause` or `errors`.
    pub(crate) calls: Vec<String>,
    /// The Step whose code left it unhandled, if that Step had ended by then.
    pub(crate) late_step: Option<String>,
}

impl From<JsError> for Thrown {
    fn from(error: JsError) -> Self {
        Self {
            error,
            calls: Vec::new(),
            late_step: None,
        }
    }
}

/// A call to the [`WorkflowHost`](crate::WorkflowHost), or to what it shares with other Runs.
#[derive(Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub(crate) enum HostCall {
    Exec(ExecRequest),
    /// Reads a Store entry.
    ReadEntry {
        key: String,
    },
    /// Reads a Store entry with its optimistic concurrency version for `update()`.
    ReadEntryVersioned {
        key: String,
    },
    /// Lists Store entries matching a literal prefix.
    ReadEntries {
        prefix: String,
    },
    SetEntry {
        key: String,
        value: JsonValue,
    },
    /// Writes a Store entry with optimistic concurrency verification for `update()`.
    UpdateEntry {
        key: String,
        value: JsonValue,
        #[serde(default)]
        expected: Option<EntryVersion>,
        #[serde(rename = "localVersion")]
        local_version: usize,
    },
    RemoveEntry {
        key: String,
    },
    /// Starts a Run, or finds the one that has the key.
    Start {
        workflow: String,
        key: String,
        payload: JsonValue,
        #[serde(default)]
        subject: Option<RunSubject>,
    },
    /// Lists Run summaries matching `filter`.
    Runs {
        #[serde(default)]
        filter: RunsFilter,
    },
    Cancel {
        run: RunId,
        reason: String,
    },
}

/// Answers what a Run's code does while it runs.
pub(crate) trait RunObserver {
    /// Reads a clock value outside Steps, where a replay has to read the same one. `after` names
    /// the durable call that ended before the read.
    fn read_journaled(&self, source: ClockSource, after: Option<String>) -> f64;
    /// Reads a clock value inside a Step.
    fn read_live(&self, source: ClockSource) -> f64;
    /// Takes a line that a Step wrote to `console`.
    fn log(&self, step: &str, level: ConsoleLevel, text: String);
}

/// A Run's live context. Dropping it loses everything that isn't in the journal.
///
/// The fields are in drop order: the handle into the context has to go before the context.
pub(crate) struct JsRun<H> {
    control: Persistent<Object<'static>>,
    realm: Realm<H>,
    outbox: Rc<RefCell<Vec<Request>>>,
    /// The Workflow's `resumeAfter`.
    pub(crate) resume_after: Option<Vec<Duration>>,
    /// The Workflow's `concurrency` cap.
    pub(crate) concurrency: Option<u32>,
    pub(crate) has_on_end: bool,
}

/// What [`JsRun::open`] finds.
struct Opened {
    control: Persistent<Object<'static>>,
    resume_after: Option<Vec<Duration>>,
    concurrency: Option<u32>,
    has_on_end: bool,
}

impl<H: ModuleHost + 'static> JsRun<H> {
    /// Evaluates an entry point and picks the Workflow to run. No code of the Workflow itself runs
    /// yet.
    pub(crate) async fn open(
        entry_path: &str,
        workflow: &str,
        host: Rc<RefCell<H>>,
        observer: Rc<dyn RunObserver>,
    ) -> Result<Self, EngineError> {
        let source = host
            .borrow_mut()
            .load(entry_path)
            .map_err(EngineError::Module)?;
        let realm = Realm::open(host).await?;
        let outbox = Rc::new(RefCell::new(Vec::new()));

        let opened = realm
            .ctx
            .async_with(async |ctx| -> Result<Opened, EngineError> {
                let eval = EvalCtx::new(&ctx, &realm.host, &realm.recorded);
                let bridge = eval.catch(create_bridge(&ctx, &realm, &outbox, &observer))?;
                let runtime = install_stead_module(&eval, Some(bridge)).await?;
                let is_workflow: Function<'_> = eval.catch(runtime.get("isWorkflow"))?;
                let control: Object<'_> = eval.catch(runtime.get("control"))?;

                let module = evaluate_entry(&eval, entry_path, source).await?;
                for definition in default_workflows(&eval, entry_path, &module, &is_workflow)? {
                    if eval.catch(definition.get::<_, String>("name"))? == workflow {
                        let options: Object<'_> = eval.catch(definition.get("options"))?;
                        let on_end: Value<'_> = eval.catch(options.get("onEnd"))?;
                        // `workflow()` has refused what isn't a length of time.
                        let resume_after = extract_resume_after(&eval, &options)?
                            .map(|waits| waits.iter().filter_map(|w| parse_duration(w)).collect());
                        let concurrency: Option<u32> = eval.catch(options.get("concurrency"))?;
                        let bind: Function<'_> = eval.catch(control.get("bind"))?;
                        eval.catch(bind.call::<_, ()>((definition,)))?;
                        return Ok(Opened {
                            control: Persistent::save(&ctx, control),
                            resume_after,
                            concurrency,
                            has_on_end: on_end.is_function(),
                        });
                    }
                }
                Err(EngineError::Definition(
                    DefinitionError::InvalidDefaultExport {
                        entry: entry_path.to_owned(),
                        reason: format!("it doesn't export the workflow '{workflow}'"),
                    },
                ))
            })
            .await;
        let opened = match opened {
            Ok(opened) => opened?,
            Err(err) => {
                return Err(map_job_error(&realm.ctx, err, &realm.host, &realm.recorded).await);
            }
        };
        Ok(Self {
            control: opened.control,
            realm,
            outbox,
            resume_after: opened.resume_after,
            concurrency: opened.concurrency,
            has_on_end: opened.has_on_end,
        })
    }

    /// Hands one thing to the code, and lets everything that sets off come to rest.
    pub(crate) async fn deliver(&self, event: Event) -> Result<Vec<Request>, EngineError> {
        self.with_events(|eval, events| {
            let ctx = eval.ctx;
            let function = |name: &str| eval.catch(events.get::<_, Function<'_>>(name));
            let called = match event {
                Event::StartBody { payload, id, key } => {
                    // `run.key` is `undefined` without a key, so it is left out.
                    let run = match key {
                        Some(key) => json!({ "id": id, "key": key }),
                        None => json!({ "id": id }),
                    };
                    function("startBody")?.call((payload.to_string(), run.to_string()))
                }
                Event::StartOnEnd {
                    payload,
                    id,
                    end: RunEnd { outcome, reason },
                    names_of_body,
                } => {
                    let end = match reason {
                        Some(reason) => json!({ "id": id, "outcome": outcome, "reason": reason }),
                        None => json!({ "id": id, "outcome": outcome }),
                    };
                    function("startOnEnd")?.call((
                        payload.to_string(),
                        end.to_string(),
                        names_of_body,
                    ))
                }
                Event::StartStep { name } => function("startStep")?.call((name,)),
                Event::GiveUpAttempt { name } => function("giveUpAttempt")?.call((name,)),
                Event::StartPool { name } => function("startPool")?.call((name,)),
                Event::FinishPool { name } => function("finishPool")?.call((name,)),
                Event::SettleCall { name, outcome } => match outcome {
                    CallOutcome::Done { value } => {
                        function("resolveCall")?.call((name, value.map(|value| value.to_string())))
                    }
                    CallOutcome::Failed { error, .. } => {
                        function("rejectCall")?.call((name, json!(error).to_string()))
                    }
                },
                Event::SettleHostCall { id, result } => match result {
                    Ok(value) => function("resolveHostCall")?
                        .call((id, value.map(|value| value.to_string()))),
                    Err(HostCallError::Message(message)) => {
                        function("rejectHostCall")?.call((id, message, Option::<String>::None))
                    }
                    Err(HostCallError::DeletedKey { workflow, key }) => {
                        let message = format!(
                            "cannot start workflow '{workflow}' with key '{key}': a Run with that key was deleted"
                        );
                        let detail = json!({
                            "code": "deleted_key",
                            "workflow": workflow,
                            "key": key,
                        })
                        .to_string();
                        function("rejectHostCall")?.call((id, message, Some(detail)))
                    }
                },
            };
            eval.catch::<()>(called)?;
            ctx.drain_jobs().map_err(|err| match err.into_value(ctx) {
                Ok(value) => eval.map_thrown_value(value),
                Err(err) => EngineError::Runtime(err.to_string()),
            })?;
            Ok(())
        })
        .await?;
        Ok(self.outbox.take())
    }

    /// Looks for an error that a promise was rejected with and that nothing has handled. If there is
    /// one, the code ends with it, and the Step whose code it was counts as failed.
    pub(crate) async fn end_with_unhandled(&self) -> Result<Vec<Request>, EngineError> {
        let first = self.realm.unhandled.0.borrow_mut().take_first();
        let Some(first) = first else {
            return Ok(Vec::new());
        };
        self.with_events(|eval, events| {
            let reason = eval.catch(first.reason.restore(eval.ctx))?;
            let end: Function<'_> = eval.catch(events.get("endWithError"))?;
            eval.catch(end.call::<_, ()>((reason,)))
        })
        .await?;
        let mut requests = self.outbox.take();
        for request in &mut requests {
            if let Request::CodeEnded(Err(thrown)) = request {
                thrown.late_step.clone_from(&first.step);
            }
        }
        Ok(requests)
    }

    /// Takes the errors that nothing has handled in a Step's code, and returns the first.
    pub(crate) async fn take_unhandled_in(
        &self,
        step: &str,
    ) -> Result<Option<Thrown>, EngineError> {
        let rejections = self.realm.unhandled.0.borrow_mut().take_step(step);
        let Some(first) = rejections.into_iter().next() else {
            return Ok(None);
        };
        self.with_events(|eval, events| {
            let reason = eval.catch(first.reason.restore(eval.ctx))?;
            let fail: Function<'_> = eval.catch(events.get("failStep"))?;
            eval.catch(fail.call::<_, ()>((step, reason)))
        })
        .await?;
        match self.outbox.borrow_mut().pop() {
            Some(Request::StepEnded { result, .. }) => Ok(result.err()),
            _ => Ok(None),
        }
    }

    async fn with_events<T>(
        &self,
        work: impl for<'a, 'js> FnOnce(&EvalCtx<'a, 'js, H>, Object<'js>) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        self.realm
            .ctx
            .with(|ctx| {
                let eval = EvalCtx::new(&ctx, &self.realm.host, &self.realm.recorded);
                let control = eval.catch(self.control.clone().restore(&ctx))?;
                let events = eval.catch(control.get("events"))?;
                work(&eval, events)
            })
            .await
    }
}

/// The error for a thrown value. `journaled` is its form in the journal when a durable call threw
/// it, whose stack is mapped already.
fn thrown<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    value: Value<'js>,
    journaled: Option<String>,
) -> JsError {
    journaled
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_else(|| eval.map_thrown_value(value).into())
}

/// The functions that `createRun` in `stead.js` calls.
fn create_bridge<'js, H: ModuleHost + 'static>(
    ctx: &Ctx<'js>,
    realm: &Realm<H>,
    outbox: &Rc<RefCell<Vec<Request>>>,
    observer: &Rc<dyn RunObserver>,
) -> rquickjs::Result<Object<'js>> {
    let bridge = Object::new(ctx.clone())?;
    let send = {
        let outbox = Rc::clone(outbox);
        move |request| outbox.borrow_mut().push(request)
    };
    let describe = {
        let host = Rc::clone(&realm.host);
        let recorded = Rc::clone(&realm.recorded);
        move |ctx: &Ctx<'js>, value: Value<'js>, journaled: Option<String>| {
            thrown(&EvalCtx::new(ctx, &host, &recorded), value, journaled)
        }
    };

    bridge.set("enter", {
        let unhandled = Rc::clone(&realm.unhandled.0);
        Func::from(move |step: Option<String>, ignore: bool| {
            let mut unhandled = unhandled.borrow_mut();
            unhandled.step = step;
            unhandled.ignore = ignore;
        })
    })?;
    bridge.set("call", {
        let send = send.clone();
        Func::from(
            move |ctx: Ctx<'js>,
                  name: String,
                  kind: String,
                  options: Option<String>,
                  pools: Vec<String>| {
                let kind: CallKind = from_name(&ctx, kind)?;
                let spec = match kind {
                    CallKind::Step => CallSpec::Step {
                        retry: options.map(|json| from_json(&ctx, &json)).transpose()?,
                    },
                    CallKind::StepTry => CallSpec::StepTry {
                        retry: options.map(|json| from_json(&ctx, &json)).transpose()?,
                    },
                    CallKind::Sleep => {
                        #[derive(Deserialize)]
                        struct SleepOptions {
                            duration: u64,
                        }
                        let json = options.ok_or_else(|| {
                            rquickjs::Exception::throw_type(&ctx, "sleep() missing duration")
                        })?;
                        let opts: SleepOptions = from_json(&ctx, &json)?;
                        CallSpec::Sleep {
                            duration: Duration::from_millis(opts.duration),
                        }
                    }
                    CallKind::Pool => {
                        #[derive(Deserialize)]
                        struct PoolOptions {
                            limit: u32,
                        }
                        let json = options.ok_or_else(|| {
                            rquickjs::Exception::throw_type(&ctx, "within() missing limit")
                        })?;
                        let opts: PoolOptions = from_json(&ctx, &json)?;
                        CallSpec::Pool { limit: opts.limit }
                    }
                };
                send(Request::Call { name, spec, pools });
                rquickjs::Result::Ok(())
            },
        )
    })?;
    bridge.set("callHost", {
        let send = send.clone();
        Func::from(
            move |ctx: Ctx<'js>, id: u32, step: Option<String>, json: String| {
                let call = from_json(&ctx, &json)?;
                send(Request::HostCall { id, step, call });
                rquickjs::Result::Ok(())
            },
        )
    })?;
    bridge.set("setMetadata", {
        let send = send.clone();
        Func::from(
            move |ctx: Ctx<'js>,
                  id: u32,
                  step: Option<String>,
                  after: Option<String>,
                  json: String| {
                let change: MetadataChange = from_json(&ctx, &json)?;
                send(Request::SetMetadata {
                    id,
                    step,
                    after,
                    change,
                });
                rquickjs::Result::Ok(())
            },
        )
    })?;
    bridge.set("endBody", {
        let send = send.clone();
        Func::from(move |ctx: Ctx<'js>, outcome: String, reason: String| {
            send(Request::EndBody(RunEnd {
                outcome: from_name::<RunOutcome>(&ctx, outcome)?,
                reason: Some(reason),
            }));
            rquickjs::Result::Ok(())
        })
    })?;
    bridge.set("stepReturned", {
        let send = send.clone();
        Func::from(move |ctx: Ctx<'js>, name: String, json: Option<String>| {
            let result = Ok(optional_from_json(&ctx, json)?);
            send(Request::StepEnded { name, result });
            rquickjs::Result::Ok(())
        })
    })?;
    bridge.set("stepThrew", {
        let send = send.clone();
        let describe = describe.clone();
        Func::from(
            move |ctx: Ctx<'js>,
                  name: String,
                  error: Value<'js>,
                  journaled: Option<String>,
                  calls: Vec<String>| {
                let error = describe(&ctx, error, journaled);
                let result = Err(Thrown {
                    error,
                    calls,
                    late_step: None,
                });
                send(Request::StepEnded { name, result });
            },
        )
    })?;
    bridge.set("poolReturned", {
        let send = send.clone();
        Func::from(move |name: String| {
            send(Request::PoolEnded { name, error: None });
        })
    })?;
    bridge.set("poolThrew", {
        let send = send.clone();
        let describe = describe.clone();
        Func::from(
            move |ctx: Ctx<'js>,
                  name: String,
                  error: Value<'js>,
                  journaled: Option<String>,
                  calls: Vec<String>| {
                let error = describe(&ctx, error, journaled);
                send(Request::PoolEnded {
                    name,
                    error: Some(Thrown {
                        error,
                        calls,
                        late_step: None,
                    }),
                });
            },
        )
    })?;
    bridge.set("codeReturned", {
        let send = send.clone();
        Func::from(move |ctx: Ctx<'js>, json: Option<String>| {
            send(Request::CodeEnded(Ok(optional_from_json(&ctx, json)?)));
            rquickjs::Result::Ok(())
        })
    })?;
    bridge.set("codeThrew", {
        let describe = describe.clone();
        Func::from(
            move |ctx: Ctx<'js>,
                  error: Value<'js>,
                  journaled: Option<String>,
                  calls: Vec<String>| {
                let error = describe(&ctx, error, journaled);
                send(Request::CodeEnded(Err(Thrown {
                    error,
                    calls,
                    late_step: None,
                })));
            },
        )
    })?;
    bridge.set(
        "describeError",
        Func::from(
            move |ctx: Ctx<'js>, error: Value<'js>, journaled: Option<String>| {
                describe(&ctx, error, journaled).to_string()
            },
        ),
    )?;
    bridge.set("readJournaled", {
        let observer = Rc::clone(observer);
        Func::from(
            move |ctx: Ctx<'js>, source: String, after: Option<String>| {
                rquickjs::Result::Ok(observer.read_journaled(from_name(&ctx, source)?, after))
            },
        )
    })?;
    bridge.set("readLive", {
        let observer = Rc::clone(observer);
        Func::from(move |ctx: Ctx<'js>, source: String| {
            rquickjs::Result::Ok(observer.read_live(from_name(&ctx, source)?))
        })
    })?;
    bridge.set("log", {
        let observer = Rc::clone(observer);
        Func::from(
            move |ctx: Ctx<'js>, step: String, level: String, text: String| {
                observer.log(&step, from_name(&ctx, level)?, text);
                rquickjs::Result::Ok(())
            },
        )
    })?;
    Ok(bridge)
}

fn from_json<T: serde::de::DeserializeOwned>(ctx: &Ctx<'_>, json: &str) -> rquickjs::Result<T> {
    serde_json::from_str(json)
        .map_err(|err| rquickjs::Exception::throw_type(ctx, &format!("unusable value: {err}")))
}

/// A value whose JSON text is missing is `undefined`, which isn't `null`.
fn optional_from_json(ctx: &Ctx<'_>, json: Option<String>) -> rquickjs::Result<Option<JsonValue>> {
    json.map(|json| from_json(ctx, &json)).transpose()
}

fn from_name<T: serde::de::DeserializeOwned>(ctx: &Ctx<'_>, name: String) -> rquickjs::Result<T> {
    serde_json::from_value(JsonValue::String(name))
        .map_err(|err| rquickjs::Exception::throw_type(ctx, &err.to_string()))
}
