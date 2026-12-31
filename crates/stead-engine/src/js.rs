//! Internal swappable JavaScript engine boundary, backed by QuickJS-NG via `rquickjs`.
//!
//! No other module in `stead-engine` imports `rquickjs`; swapping the JS engine requires changing
//! only this module.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::convert::Coerced;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::{Declared, Evaluated};
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Exception, FromJs, Function,
    JobError, Module, Object, Persistent, Value,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
use crate::duration::parse_duration;
use crate::modules::{ModuleError, STEAD_MODULE_NAME};
use crate::schema::validate;
use crate::strip::{MappedStack, StackFrame};
use crate::triggers::ParsedTrigger;

mod run;

pub(crate) use run::{
    CallSpec, Event, HostCall, HostCallError, JsRun, Request, RunObserver, Thrown,
};

/// How long evaluating one entry point may take. All it has to do is define its Workflows.
const LOAD_TIMEOUT: Duration = Duration::from_secs(5);

const STEAD_INTERNAL_MODULE: &str = "stead:internal";
const STEAD_INTERNAL_SOURCE: &str = include_str!("stead.js");
const STEAD_BRIDGE_GLOBAL: &str = "__stead_init__";
const STEAD_PUBLIC_SOURCE: &str = "\
const { workflow, every, daily, s, step, sleep, within, title, tags, subject, exec, stop, skip, start, runs, cancel, store, DeletedKeyError } = globalThis.__stead_init__;
export { workflow, every, daily, s, step, sleep, within, title, tags, subject, exec, stop, skip, start, runs, cancel, store, DeletedKeyError };
";

/// Structured kind for typed errors thrown by the `stead` module, preserved across journal replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum JsErrorKind {
    /// `DeletedKeyError`: `start()` targeted a `(workflow, key)` whose Run was deleted.
    DeletedKey {
        /// The Workflow's name.
        workflow: String,
        /// The key that belonged to the deleted Run.
        key: String,
    },
}

/// An uncaught JavaScript error with a source-mapped stack trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsError {
    /// Error class name when thrown as an `Error` instance (e.g. `"Error"`, `"TypeError"`).
    pub name: Option<String>,
    /// Error message or stringified thrown value.
    pub message: String,
    /// Formatted stack trace remapped back to original `.ts` files and lines.
    pub stack: String,
    /// Parsed stack frames remapped back to original `.ts` files and lines.
    pub frames: Vec<StackFrame>,
    /// Structured kind for typed errors thrown by the `stead` module, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Box<JsErrorKind>>,
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) if !self.message.is_empty() => write!(f, "{name}: {}", self.message)?,
            Some(name) => write!(f, "{name}")?,
            None => write!(f, "{}", self.message)?,
        }
        if !self.stack.is_empty() {
            write!(f, "\n{}", self.stack)?;
        }
        Ok(())
    }
}

impl std::error::Error for JsError {}

impl JsError {
    /// An error that no JavaScript threw, so it has no stack.
    pub(crate) fn without_stack(message: impl Into<String>) -> Self {
        Self {
            name: None,
            message: message.into(),
            stack: String::new(),
            frames: Vec::new(),
            kind: None,
        }
    }
}

/// Engine-neutral module resolution, loading, and stack remapping callbacks supplied by `load.rs`.
pub(crate) trait ModuleHost {
    fn resolve(&mut self, importer: &str, specifier: &str) -> Result<String, ModuleError>;
    fn load(&mut self, canonical_name: &str) -> Result<String, ModuleError>;
    fn remap_stack(&self, raw_stack: &str) -> MappedStack;
}

/// Engine-neutral errors returned across the internal JS engine boundary.
#[derive(Debug)]
pub(crate) enum EngineError {
    Module(ModuleError),
    Definition(DefinitionError),
    Script(JsError),
    Runtime(String),
}

impl From<EngineError> for JsError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::Module(err) => Self::without_stack(err.to_string()),
            EngineError::Definition(err) => Self::without_stack(err.to_string()),
            EngineError::Script(err) => err,
            EngineError::Runtime(message) => Self::without_stack(message),
        }
    }
}

/// Internal swappable JS engine interface for loading a folder. [`JsRun`] runs a loaded Workflow.
pub(crate) trait JsEngine {
    async fn load_entry<H: ModuleHost + 'static>(
        &self,
        entry_path: &str,
        host: Rc<RefCell<H>>,
    ) -> Result<Vec<WorkflowDefinition>, EngineError>;
}

/// QuickJS-NG implementation of [`JsEngine`] via `rquickjs` (`futures` + `loader`).
#[derive(Debug, Default)]
pub(crate) struct QuickJsEngine;

/// Carries structured [`ModuleError`] values across `rquickjs`'s loader exceptions keyed by unique
/// tag so concurrent dynamic imports never overwrite one another and QuickJS's 255-byte error
/// truncation never strips the tag.
#[derive(Default)]
struct RecordedModuleError {
    next_id: u64,
    entries: BTreeMap<String, ModuleError>,
}

impl RecordedModuleError {
    fn record(&mut self, err: ModuleError) -> String {
        self.next_id += 1;
        let tag = format!("[stead-module-error:#{}]", self.next_id);
        let msg = format!("{tag} {err}");
        self.entries.insert(tag, err);
        msg
    }

    fn take_if_matches(&mut self, message: &str) -> Option<ModuleError> {
        let matched_tag = self
            .entries
            .keys()
            .find(|tag| message.contains(tag.as_str()))
            .cloned()?;
        self.entries.remove(&matched_tag)
    }
}

/// A promise that rejected without a handler.
struct UnhandledRejection {
    promise: Persistent<Value<'static>>,
    reason: Persistent<Value<'static>>,
    /// The Step whose code was running.
    step: Option<String>,
}

/// Tracks promises that rejected without a handler.
#[derive(Default)]
struct UnhandledRejections {
    pending: Vec<UnhandledRejection>,
    /// The Step whose code is running, if a Run's is.
    step: Option<String>,
    /// Whether that code is left over from an attempt that was given up, so nobody cares.
    ignore: bool,
}

impl UnhandledRejections {
    fn track<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        promise: Value<'js>,
        reason: Value<'js>,
        handled: bool,
    ) {
        if handled {
            if let Some(pos) = self.pending.iter().position(|rejection| {
                rejection
                    .promise
                    .clone()
                    .restore(ctx)
                    .is_ok_and(|p| p == promise)
            }) {
                self.pending.remove(pos);
            }
        } else if !self.ignore {
            self.pending.push(UnhandledRejection {
                promise: Persistent::save(ctx, promise),
                reason: Persistent::save(ctx, reason),
                step: self.step.clone(),
            });
        }
    }

    fn take_first(&mut self) -> Option<UnhandledRejection> {
        self.pending.drain(..).next()
    }

    /// Takes the rejections of one Step's code, in order.
    fn take_step(&mut self, step: &str) -> Vec<UnhandledRejection> {
        self.pending
            .extract_if(.., |rejection| rejection.step.as_deref() == Some(step))
            .collect()
    }

    fn take_all(&mut self) -> Vec<UnhandledRejection> {
        std::mem::take(&mut self.pending)
    }
}

/// RAII drop guard ensuring all [`Persistent`] JS handles in [`UnhandledRejections`] are released
/// before `AsyncContext` and `AsyncRuntime` drop on normal exit, error, panic, or cancellation.
struct UnhandledRejectionsGuard(Rc<RefCell<UnhandledRejections>>);

impl Drop for UnhandledRejectionsGuard {
    fn drop(&mut self) {
        // Move handles out before dropping so the `RefCell` borrow ends before `JS_FreeValue`.
        let pending = self.0.borrow_mut().take_all();
        drop(pending);
    }
}

struct HostResolver<H> {
    host: Rc<RefCell<H>>,
    recorded: Rc<RefCell<RecordedModuleError>>,
}

impl<H: ModuleHost + 'static> Resolver for HostResolver<H> {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        match self.host.borrow_mut().resolve(base, name) {
            Ok(resolved) => Ok(resolved),
            Err(err) => {
                let message = self.recorded.borrow_mut().record(err);
                Err(Exception::throw_message(ctx, &message))
            }
        }
    }
}

struct HostLoader<H> {
    host: Rc<RefCell<H>>,
    recorded: Rc<RefCell<RecordedModuleError>>,
}

impl<H: ModuleHost + 'static> Loader for HostLoader<H> {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = match self.host.borrow_mut().load(name) {
            Ok(code) => code,
            Err(err) => {
                let message = self.recorded.borrow_mut().record(err);
                return Err(Exception::throw_message(ctx, &message));
            }
        };
        Module::declare(ctx.clone(), name, source)
    }
}

/// Bundles the QuickJS context with the host and recorded module errors for error mapping and JSON
/// extraction within one evaluation turn.
struct EvalCtx<'a, 'js, H> {
    ctx: &'a Ctx<'js>,
    host: &'a Rc<RefCell<H>>,
    recorded: &'a Rc<RefCell<RecordedModuleError>>,
}

impl<'a, 'js, H: ModuleHost> EvalCtx<'a, 'js, H> {
    fn new(
        ctx: &'a Ctx<'js>,
        host: &'a Rc<RefCell<H>>,
        recorded: &'a Rc<RefCell<RecordedModuleError>>,
    ) -> Self {
        Self {
            ctx,
            host,
            recorded,
        }
    }

    fn catch<T>(&self, result: rquickjs::Result<T>) -> Result<T, EngineError> {
        result
            .catch(self.ctx)
            .map_err(|err| self.map_caught_error(err))
    }

    fn map_caught_error(&self, err: CaughtError<'js>) -> EngineError {
        match err {
            CaughtError::Exception(exc) => self.classify_exception(&exc),
            CaughtError::Value(val) => self.map_thrown_value(val),
            CaughtError::Error(err) => EngineError::Runtime(err.to_string()),
        }
    }

    fn map_thrown_value(&self, val: Value<'js>) -> EngineError {
        if let Some(obj) = val.as_object()
            && let Some(exc) = Exception::from_object(obj.clone())
        {
            return self.classify_exception(&exc);
        }
        let message = Coerced::<String>::from_js(self.ctx, val.clone())
            .map(|s| s.0)
            .unwrap_or_else(|_| format!("{val:?}"));
        if let Some(module_err) = self.recorded.borrow_mut().take_if_matches(&message) {
            return EngineError::Module(module_err);
        }
        EngineError::Script(JsError::without_stack(message))
    }

    fn classify_exception(&self, exc: &Exception<'_>) -> EngineError {
        let name = exc
            .as_object()
            .get::<_, Option<Coerced<String>>>("name")
            .ok()
            .flatten()
            .map(|s| s.0);
        let message = exc.message().unwrap_or_default();
        if let Some(module_err) = self.recorded.borrow_mut().take_if_matches(&message) {
            return EngineError::Module(module_err);
        }
        let raw_stack = exc.stack().unwrap_or_default();
        let mapped = self.host.borrow().remap_stack(&raw_stack);
        let obj = exc.as_object();
        let code = obj.get::<_, Option<String>>("code").ok().flatten();
        let kind = if code.as_deref() == Some("deleted_key")
            && let Ok(Some(workflow)) = obj.get::<_, Option<String>>("workflow")
            && let Ok(Some(key)) = obj.get::<_, Option<String>>("key")
        {
            Some(Box::new(JsErrorKind::DeletedKey { workflow, key }))
        } else {
            None
        };
        EngineError::Script(JsError {
            name,
            message,
            stack: mapped.stack,
            frames: mapped.frames,
            kind,
        })
    }

    fn to_json<T: DeserializeOwned>(
        &self,
        val: Value<'js>,
        entry_path: &str,
        not_serializable_reason: impl FnOnce() -> String,
        invalid_json_reason: impl FnOnce(serde_json::Error) -> String,
    ) -> Result<T, EngineError> {
        let Some(json_str) = self.catch(self.ctx.json_stringify(val))? else {
            return Err(EngineError::Definition(
                DefinitionError::InvalidDefinition {
                    entry: entry_path.to_owned(),
                    reason: not_serializable_reason(),
                },
            ));
        };
        let json_text = json_str
            .to_string()
            .map_err(|err| EngineError::Runtime(err.to_string()))?;
        serde_json::from_str(&json_text).map_err(|err| {
            EngineError::Definition(DefinitionError::InvalidDefinition {
                entry: entry_path.to_owned(),
                reason: invalid_json_reason(err),
            })
        })
    }
}

/// One QuickJS runtime and context, with a host that provides its modules.
///
/// The fields are in drop order: every [`Persistent`] handle has to go before the runtime.
struct Realm<H> {
    unhandled: UnhandledRejectionsGuard,
    ctx: AsyncContext,
    rt: AsyncRuntime,
    host: Rc<RefCell<H>>,
    recorded: Rc<RefCell<RecordedModuleError>>,
}

impl<H: ModuleHost + 'static> Realm<H> {
    async fn open(host: Rc<RefCell<H>>) -> Result<Self, EngineError> {
        let recorded = Rc::new(RefCell::new(RecordedModuleError::default()));
        let rt = AsyncRuntime::new().map_err(|err| EngineError::Runtime(err.to_string()))?;
        rt.set_loader(
            HostResolver {
                host: Rc::clone(&host),
                recorded: Rc::clone(&recorded),
            },
            HostLoader {
                host: Rc::clone(&host),
                recorded: Rc::clone(&recorded),
            },
        )
        .await;

        let ctx = AsyncContext::full(&rt)
            .await
            .map_err(|err| EngineError::Runtime(err.to_string()))?;

        let unhandled = Rc::new(RefCell::new(UnhandledRejections::default()));
        let tracker = Rc::clone(&unhandled);
        rt.set_host_promise_rejection_tracker(Some(Box::new(
            move |ctx, promise, reason, handled| {
                tracker.borrow_mut().track(&ctx, promise, reason, handled);
            },
        )))
        .await;

        Ok(Self {
            unhandled: UnhandledRejectionsGuard(unhandled),
            ctx,
            rt,
            host,
            recorded,
        })
    }
}

impl JsEngine for QuickJsEngine {
    async fn load_entry<H: ModuleHost + 'static>(
        &self,
        entry_path: &str,
        host: Rc<RefCell<H>>,
    ) -> Result<Vec<WorkflowDefinition>, EngineError> {
        let entry_source = host
            .borrow_mut()
            .load(entry_path)
            .map_err(EngineError::Module)?;
        let realm = Realm::open(host).await?;
        // Code that never ends would keep whoever loads the folder waiting forever.
        let is_late = Rc::new(Cell::new(false));
        let (deadline, interrupted) = (Instant::now() + LOAD_TIMEOUT, Rc::clone(&is_late));
        let interrupt = move || {
            interrupted.set(Instant::now() >= deadline);
            interrupted.get()
        };
        realm
            .rt
            .set_interrupt_handler(Some(Box::new(interrupt)))
            .await;
        let loaded = run_entry(&realm, entry_path, entry_source).await;
        if is_late.get() {
            return Err(EngineError::Runtime(format!(
                "evaluating it took longer than {} s",
                LOAD_TIMEOUT.as_secs()
            )));
        }
        loaded
    }
}

async fn run_entry<H: ModuleHost + 'static>(
    realm: &Realm<H>,
    entry_path: &str,
    entry_source: String,
) -> Result<Vec<WorkflowDefinition>, EngineError> {
    let Realm {
        ctx,
        rt,
        host,
        recorded,
        unhandled,
    } = realm;

    let eval_result = ctx
        .async_with(
            async |ctx| -> Result<Vec<WorkflowDefinition>, EngineError> {
                let eval = EvalCtx::new(&ctx, host, recorded);
                let runtime = install_stead_module(&eval, None).await?;
                let is_workflow: Function<'_> = eval.catch(runtime.get("isWorkflow"))?;
                let evaluated = evaluate_entry(&eval, entry_path, entry_source).await?;
                default_workflows(&eval, entry_path, &evaluated, &is_workflow)?
                    .into_iter()
                    .map(|item| decode_workflow_definition(&eval, entry_path, item))
                    .collect()
            },
        )
        .await;

    let defs = match eval_result {
        Ok(inner) => inner?,
        Err(job_err) => return Err(map_job_error(ctx, job_err, host, recorded).await),
    };

    if let Err(job_err) = rt.idle().await {
        return Err(map_job_error(ctx, job_err, host, recorded).await);
    }

    let first_unhandled = unhandled.0.borrow_mut().take_first();
    if let Some(first) = first_unhandled {
        let err = ctx
            .with(|ctx| {
                let eval = EvalCtx::new(&ctx, host, recorded);
                match first.reason.restore(&ctx) {
                    Ok(val) => eval.map_thrown_value(val),
                    Err(err) => EngineError::Runtime(err.to_string()),
                }
            })
            .await;
        return Err(err);
    }

    Ok(defs)
}

async fn evaluate_entry<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    entry_path: &str,
    entry_source: String,
) -> Result<Module<'js, Evaluated>, EngineError> {
    let declared = eval.catch(Module::declare(eval.ctx.clone(), entry_path, entry_source))?;
    let (evaluated, promise) = eval.catch(declared.eval())?;
    eval.catch(promise.into_future::<Value>().await)?;
    Ok(evaluated)
}

/// Evaluates the `stead` module so that workflows can import it, and returns what
/// `createSteadRuntime` in `stead.js` returned. A Run passes the `bridge` its code calls.
async fn install_stead_module<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    bridge: Option<Object<'js>>,
) -> Result<Object<'js>, EngineError> {
    let internal = eval.catch(Module::declare(
        eval.ctx.clone(),
        STEAD_INTERNAL_MODULE,
        STEAD_INTERNAL_SOURCE,
    ))?;
    let (evaluated, promise) = eval.catch(internal.eval())?;
    eval.catch(promise.into_future::<Value>().await)?;

    let create_runtime: Function<'js> = eval.catch(evaluated.get("createSteadRuntime"))?;
    let checker = eval.catch(Function::new(eval.ctx.clone(), check_schema_value))?;
    let parser = eval.catch(Function::new(eval.ctx.clone(), duration_millis))?;
    let runtime_obj: Object<'js> = eval.catch(create_runtime.call((checker, parser, bridge)))?;
    let exports: Object<'js> = eval.catch(runtime_obj.get("exports"))?;

    let globals = eval.ctx.globals();
    eval.catch(globals.set(STEAD_BRIDGE_GLOBAL, exports))?;

    let public_res = async {
        let public = eval.catch(Module::declare(
            eval.ctx.clone(),
            STEAD_MODULE_NAME,
            STEAD_PUBLIC_SOURCE,
        ))?;
        let (_evaluated, promise) = eval.catch(public.eval())?;
        eval.catch(promise.into_future::<Value>().await)?;
        Ok(())
    }
    .await;

    let _ = globals.remove(STEAD_BRIDGE_GLOBAL);
    public_res?;

    Ok(runtime_obj)
}

/// How many milliseconds a length of time is, or nothing if `text` isn't one.
fn duration_millis(text: String) -> Option<f64> {
    parse_duration(&text).map(|length| length.as_millis() as f64)
}

/// The host side of an `s` schema's `check()`: JSON text in, the list of mismatches out.
fn check_schema_value(ctx: Ctx<'_>, schema: String, value: String) -> rquickjs::Result<String> {
    let checked = || -> Result<String, String> {
        let schema = serde_json::from_str(&schema).map_err(|err| err.to_string())?;
        let value = serde_json::from_str(&value).map_err(|err| err.to_string())?;
        let found = validate(&schema, &value).map_err(|err| err.to_string())?;
        serde_json::to_string(&found).map_err(|err| err.to_string())
    };
    checked().map_err(|reason| Exception::throw_type(&ctx, &format!("check() failed: {reason}")))
}

async fn map_job_error<H: ModuleHost>(
    ctx: &AsyncContext,
    job_err: JobError,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> EngineError {
    ctx.with(|ctx| {
        let eval = EvalCtx::new(&ctx, host, recorded);
        match job_err.into_value(&ctx) {
            Ok(val) => eval.map_thrown_value(val),
            Err(err) => EngineError::Runtime(err.to_string()),
        }
    })
    .await
}

/// The Workflow definitions that a module exports by default, as `workflow()` returned them.
fn default_workflows<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    entry_path: &str,
    module: &Module<'js, Evaluated>,
    is_workflow: &Function<'js>,
) -> Result<Vec<Object<'js>>, EngineError> {
    let ns = eval.catch(module.namespace())?;
    if !eval.catch(ns.contains_key("default"))? {
        return Err(EngineError::Definition(
            DefinitionError::MissingDefaultExport {
                entry: entry_path.to_owned(),
            },
        ));
    }

    let default_val: Value<'js> = eval.catch(ns.get("default"))?;
    if default_val.is_undefined() || default_val.is_null() {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefaultExport {
                entry: entry_path.to_owned(),
                reason:
                    "expected a workflow definition or array of definitions, got null/undefined"
                        .to_owned(),
            },
        ));
    }

    let items: Vec<Value<'js>> = if let Some(arr) = default_val.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for idx in 0..arr.len() {
            out.push(eval.catch(arr.get(idx))?);
        }
        out
    } else {
        vec![default_val]
    };

    let mut workflows = Vec::with_capacity(items.len());
    for item in items {
        if !eval.catch(is_workflow.call::<_, bool>((item.clone(),)))? {
            return Err(EngineError::Definition(
                DefinitionError::InvalidDefaultExport {
                    entry: entry_path.to_owned(),
                    reason: "export default entries must be created with workflow()".to_owned(),
                },
            ));
        }
        workflows.push(
            item.into_object()
                .expect("isWorkflow only returns true for plain objects"),
        );
    }
    Ok(workflows)
}

fn decode_workflow_definition<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    entry_path: &str,
    obj: Object<'js>,
) -> Result<WorkflowDefinition, EngineError> {
    let name: String = eval.catch(obj.get("name"))?;
    let options: Object<'js> = eval.catch(obj.get("options"))?;

    let payload = extract_optional_schema(eval, entry_path, &options, "payload")?;
    let returns = extract_optional_schema(eval, entry_path, &options, "returns")?;
    let triggers = extract_triggers(eval, entry_path, &options)?;
    let resume_after = extract_resume_after(eval, &options)?;
    let asks = extract_asks(eval, &options)?;
    let concurrency: Option<u32> = eval.catch(options.get("concurrency"))?;
    let on_end_val: Value<'js> = eval.catch(options.get("onEnd"))?;
    let has_on_end = on_end_val.is_function();

    Ok(WorkflowDefinition {
        name,
        payload,
        returns,
        triggers,
        resume_after,
        asks,
        concurrency,
        has_on_end,
    })
}

fn extract_optional_schema<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    entry_path: &str,
    options: &Object<'js>,
    key: &str,
) -> Result<Option<JsonValue>, EngineError> {
    let val: Value<'js> = eval.catch(options.get(key))?;
    if val.is_undefined() {
        return Ok(None);
    }

    let schema_val = if let Some(obj) = val.as_object() {
        let to_json_val: Value<'js> = eval.catch(obj.get("toJSONSchema"))?;
        if let Some(to_json_fn) = to_json_val.into_function() {
            eval.catch(to_json_fn.call::<_, Value<'js>>((rquickjs::function::This(obj.clone()),)))?
        } else {
            val
        }
    } else {
        val
    };

    let parsed: JsonValue = eval.to_json(
        schema_val,
        entry_path,
        || format!("workflow option '{key}' did not serialize to JSON Schema"),
        |err| format!("workflow option '{key}' produced invalid JSON: {err}"),
    )?;
    Ok(Some(parsed))
}

fn extract_triggers<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    entry_path: &str,
    options: &Object<'js>,
) -> Result<Vec<TriggerSpec>, EngineError> {
    let val: Value<'js> = eval.catch(options.get("triggers"))?;
    if val.is_undefined() {
        return Ok(Vec::new());
    }
    let specs: Vec<TriggerSpec> = eval.to_json(
        val,
        entry_path,
        || "workflow option 'triggers' could not be serialized".to_owned(),
        |err| format!("invalid trigger specification: {err}"),
    )?;
    for spec in &specs {
        ParsedTrigger::parse(spec).map_err(|err| {
            EngineError::Definition(DefinitionError::InvalidDefinition {
                entry: entry_path.to_owned(),
                reason: err.to_string(),
            })
        })?;
    }
    Ok(specs)
}

fn extract_resume_after<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    options: &Object<'js>,
) -> Result<Option<Vec<String>>, EngineError> {
    let val: Value<'js> = eval.catch(options.get("resumeAfter"))?;
    if val.is_undefined() {
        return Ok(None);
    }
    let list: Vec<String> = eval.catch(Vec::<String>::from_js(eval.ctx, val))?;
    Ok(Some(list))
}

fn extract_asks<'js, H: ModuleHost>(
    eval: &EvalCtx<'_, 'js, H>,
    options: &Object<'js>,
) -> Result<BTreeMap<String, String>, EngineError> {
    let val: Value<'js> = eval.catch(options.get("asks"))?;
    if val.is_undefined() {
        return Ok(BTreeMap::new());
    }
    let Some(obj) = val.into_object() else {
        return Ok(BTreeMap::new());
    };
    let mut asks = BTreeMap::new();
    for entry in obj.props::<String, String>() {
        let (kind, label) = eval.catch(entry)?;
        asks.insert(kind, label);
    }
    Ok(asks)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use super::{JsEngine, ModuleHost, QuickJsEngine};
    use crate::modules::ModuleError;
    use crate::strip::MappedStack;

    struct PanickingRemapHost;

    impl ModuleHost for PanickingRemapHost {
        fn resolve(&mut self, importer: &str, specifier: &str) -> Result<String, ModuleError> {
            Err(ModuleError::NotFound {
                importer: importer.to_owned(),
                specifier: specifier.to_owned(),
            })
        }

        fn load(&mut self, _canonical_name: &str) -> Result<String, ModuleError> {
            Ok("Promise.reject(new Error('unhandled')); throw new Error('boom');".to_owned())
        }

        fn remap_stack(&self, _raw_stack: &str) -> MappedStack {
            panic!("simulated host panic during stack remapping");
        }
    }

    #[test]
    fn unwinding_panic_with_unhandled_rejection_drops_cleanly_without_aborting() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(async {
                let host = Rc::new(RefCell::new(PanickingRemapHost));
                let _ = QuickJsEngine.load_entry("panic.ts", host).await;
            });
        }));
        assert!(outcome.is_err(), "expected simulated host panic to unwind");
    }
}
