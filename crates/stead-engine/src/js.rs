//! Internal swappable JavaScript engine boundary, backed by QuickJS-NG via `rquickjs`.
//!
//! No other module in `stead-engine` imports `rquickjs`; swapping the JS engine requires changing
//! only this module.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use rquickjs::convert::Coerced;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::{Declared, Evaluated};
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Exception, FromJs, Function,
    JobError, Module, Object, Value,
};
use serde_json::Value as JsonValue;

use crate::definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
use crate::modules::{ModuleError, STEAD_MODULE_NAME};
use crate::strip::{MappedStack, StackFrame};

const STEAD_INTERNAL_MODULE: &str = "stead:internal";
const STEAD_INTERNAL_SOURCE: &str = include_str!("stead.js");
const STEAD_BRIDGE_GLOBAL: &str = "__stead_init__";
const STEAD_PUBLIC_SOURCE: &str = "const { workflow, every, daily } = globalThis.__stead_init__;\nexport { workflow, every, daily };\n";

/// An uncaught JavaScript error with a source-mapped stack trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsError {
    /// Error class name when thrown as an `Error` instance (e.g. `"Error"`, `"TypeError"`).
    pub name: Option<String>,
    /// Error message or stringified thrown value.
    pub message: String,
    /// Formatted stack trace remapped back to original `.ts` files and lines.
    pub stack: String,
    /// Parsed stack frames remapped back to original `.ts` files and lines.
    pub frames: Vec<StackFrame>,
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

/// Internal swappable JS engine interface.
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

/// Carries structured [`ModuleError`] values across `rquickjs`'s string-only loader errors without
/// being affected by QuickJS's 255-byte error message truncation.
#[derive(Default)]
struct RecordedModuleError {
    next_id: u64,
    latest: Option<(String, ModuleError)>,
}

impl RecordedModuleError {
    fn record(&mut self, err: ModuleError) -> String {
        self.next_id += 1;
        let tag = format!("[stead-module-error:#{}]", self.next_id);
        let msg = format!("{tag} {err}");
        self.latest = Some((tag, err));
        msg
    }

    fn take_if_matches(&mut self, message: &str) -> Option<ModuleError> {
        let matches = self
            .latest
            .as_ref()
            .is_some_and(|(tag, _)| message.contains(tag));
        if matches {
            self.latest.take().map(|(_, err)| err)
        } else {
            None
        }
    }

    fn take_any(&mut self) -> Option<ModuleError> {
        self.latest.take().map(|(_, err)| err)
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

        let entry_owned = entry_path.to_owned();
        let host_for_eval = Rc::clone(&host);
        let recorded_for_eval = Rc::clone(&recorded);

        let eval_result = ctx
            .async_with(
                async |ctx| -> Result<Vec<WorkflowDefinition>, EngineError> {
                    let is_workflow =
                        install_stead_module(&ctx, &host_for_eval, &recorded_for_eval).await?;

                    let declared = Module::declare(ctx.clone(), entry_owned.as_str(), entry_source)
                        .catch(&ctx)
                        .map_err(|err| {
                            map_caught_error(&ctx, err, &host_for_eval, &recorded_for_eval)
                        })?;

                    let (evaluated, promise) = declared.eval().catch(&ctx).map_err(|err| {
                        map_caught_error(&ctx, err, &host_for_eval, &recorded_for_eval)
                    })?;

                    promise
                        .into_future::<Value>()
                        .await
                        .catch(&ctx)
                        .map_err(|err| {
                            map_caught_error(&ctx, err, &host_for_eval, &recorded_for_eval)
                        })?;

                    extract_definitions(
                        &ctx,
                        &entry_owned,
                        &evaluated,
                        &is_workflow,
                        &host_for_eval,
                        &recorded_for_eval,
                    )
                },
            )
            .await;

        let defs = match eval_result {
            Ok(inner) => inner?,
            Err(job_err) => return Err(map_job_error(&ctx, job_err, &host, &recorded).await),
        };

        if let Err(job_err) = rt.idle().await {
            return Err(map_job_error(&ctx, job_err, &host, &recorded).await);
        }

        drop(ctx);
        drop(rt);
        Ok(defs)
    }
}

async fn install_stead_module<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<Function<'js>, EngineError> {
    let internal = Module::declare(ctx.clone(), STEAD_INTERNAL_MODULE, STEAD_INTERNAL_SOURCE)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let (evaluated, promise) = internal
        .eval()
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    promise
        .into_future::<Value>()
        .await
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

    let create_runtime: Function<'js> = evaluated
        .get("createSteadRuntime")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let runtime_obj: Object<'js> = create_runtime
        .call(())
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let exports: Object<'js> = runtime_obj
        .get("exports")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let is_workflow: Function<'js> = runtime_obj
        .get("isWorkflow")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

    let globals = ctx.globals();
    globals
        .set(STEAD_BRIDGE_GLOBAL, exports)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

    let public_res = async {
        let public = Module::declare(ctx.clone(), STEAD_MODULE_NAME, STEAD_PUBLIC_SOURCE)
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
        let (_evaluated, promise) = public
            .eval()
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
        promise
            .into_future::<Value>()
            .await
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
        Ok(())
    }
    .await;

    let _ = globals.remove(STEAD_BRIDGE_GLOBAL);
    public_res?;

    Ok(is_workflow)
}

async fn map_job_error<H: ModuleHost>(
    ctx: &AsyncContext,
    job_err: JobError,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> EngineError {
    ctx.with(|ctx| match job_err.into_value(&ctx) {
        Ok(val) => map_thrown_value(&ctx, val, host, recorded),
        Err(err) => EngineError::Runtime(err.to_string()),
    })
    .await
}

fn map_caught_error<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    err: CaughtError<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> EngineError {
    match err {
        CaughtError::Exception(exc) => classify_exception(&exc, host, recorded),
        CaughtError::Value(val) => map_thrown_value(ctx, val, host, recorded),
        CaughtError::Error(err) => {
            if let Some(module_err) = recorded.borrow_mut().take_any() {
                return EngineError::Module(module_err);
            }
            EngineError::Runtime(err.to_string())
        }
    }
}

fn map_thrown_value<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> EngineError {
    if let Some(obj) = val.as_object()
        && let Some(exc) = Exception::from_object(obj.clone())
    {
        return classify_exception(&exc, host, recorded);
    }
    let message = Coerced::<String>::from_js(ctx, val.clone())
        .map(|s| s.0)
        .unwrap_or_else(|_| format!("{val:?}"));
    if let Some(module_err) = recorded.borrow_mut().take_if_matches(&message) {
        return EngineError::Module(module_err);
    }
    EngineError::Script(JsError {
        name: None,
        message,
        stack: String::new(),
        frames: Vec::new(),
    })
}

fn classify_exception<H: ModuleHost>(
    exc: &Exception<'_>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> EngineError {
    let name = exc
        .as_object()
        .get::<_, Option<Coerced<String>>>("name")
        .ok()
        .flatten()
        .map(|s| s.0);
    let message = exc.message().unwrap_or_default();
    if let Some(module_err) = recorded.borrow_mut().take_if_matches(&message) {
        return EngineError::Module(module_err);
    }
    let raw_stack = exc.stack().unwrap_or_default();
    let mapped = host.borrow().remap_stack(&raw_stack);
    EngineError::Script(JsError {
        name,
        message,
        stack: mapped.stack,
        frames: mapped.frames,
    })
}

fn extract_definitions<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    entry_path: &str,
    module: &Module<'js, Evaluated>,
    is_workflow: &Function<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<Vec<WorkflowDefinition>, EngineError> {
    let ns = module
        .namespace()
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

    let has_default = ns
        .contains_key("default")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if !has_default {
        return Err(EngineError::Definition(
            DefinitionError::MissingDefaultExport {
                entry: entry_path.to_owned(),
            },
        ));
    }

    let default_val: Value<'js> = ns
        .get("default")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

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
            let item: Value<'js> = arr
                .get(idx)
                .catch(ctx)
                .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
            out.push(item);
        }
        out
    } else {
        vec![default_val]
    };

    let mut definitions = Vec::with_capacity(items.len());
    for item in items {
        definitions.push(decode_workflow_definition(
            ctx,
            entry_path,
            item,
            is_workflow,
            host,
            recorded,
        )?);
    }

    Ok(definitions)
}

fn decode_workflow_definition<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    entry_path: &str,
    value: Value<'js>,
    is_workflow: &Function<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<WorkflowDefinition, EngineError> {
    let valid: bool = is_workflow
        .call((value.clone(),))
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if !valid {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefaultExport {
                entry: entry_path.to_owned(),
                reason: "export default entries must be created with workflow()".to_owned(),
            },
        ));
    }

    let obj = value
        .into_object()
        .expect("isWorkflow only returns true for plain objects");
    let name: String = obj
        .get("name")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let options: Object<'js> = obj
        .get("options")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;

    let payload = extract_optional_schema(ctx, entry_path, &options, "payload", host, recorded)?;
    let returns = extract_optional_schema(ctx, entry_path, &options, "returns", host, recorded)?;
    let triggers = extract_triggers(ctx, entry_path, &options, host, recorded)?;
    let resume_after = extract_resume_after(ctx, &options, host, recorded)?;
    let asks = extract_asks(ctx, &options, host, recorded)?;
    let concurrency: Option<u32> = options
        .get("concurrency")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    let on_end_val: Value<'js> = options
        .get("onEnd")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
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
    ctx: &Ctx<'js>,
    entry_path: &str,
    options: &Object<'js>,
    key: &str,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<Option<JsonValue>, EngineError> {
    let val: Value<'js> = options
        .get(key)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if val.is_undefined() {
        return Ok(None);
    }

    let schema_val = if let Some(obj) = val.as_object() {
        let to_json_val: Value<'js> = obj
            .get("toJSONSchema")
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
        if let Some(to_json_fn) = to_json_val.into_function() {
            to_json_fn
                .call::<_, Value<'js>>((rquickjs::function::This(obj.clone()),))
                .catch(ctx)
                .map_err(|err| map_caught_error(ctx, err, host, recorded))?
        } else {
            val
        }
    } else {
        val
    };

    let Some(json_str) = ctx
        .json_stringify(schema_val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?
    else {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefinition {
                entry: entry_path.to_owned(),
                reason: format!("workflow option '{key}' did not serialize to JSON Schema"),
            },
        ));
    };

    let json_text = json_str
        .to_string()
        .map_err(|err| EngineError::Runtime(err.to_string()))?;
    let parsed: JsonValue = serde_json::from_str(&json_text).map_err(|err| {
        EngineError::Definition(DefinitionError::InvalidDefinition {
            entry: entry_path.to_owned(),
            reason: format!("workflow option '{key}' produced invalid JSON: {err}"),
        })
    })?;
    Ok(Some(parsed))
}

fn extract_triggers<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    entry_path: &str,
    options: &Object<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<Vec<TriggerSpec>, EngineError> {
    let val: Value<'js> = options
        .get("triggers")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if val.is_undefined() {
        return Ok(Vec::new());
    }
    let Some(json_str) = ctx
        .json_stringify(val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?
    else {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefinition {
                entry: entry_path.to_owned(),
                reason: "workflow option 'triggers' could not be serialized".to_owned(),
            },
        ));
    };
    let json_text = json_str
        .to_string()
        .map_err(|err| EngineError::Runtime(err.to_string()))?;
    serde_json::from_str(&json_text).map_err(|err| {
        EngineError::Definition(DefinitionError::InvalidDefinition {
            entry: entry_path.to_owned(),
            reason: format!("invalid trigger specification: {err}"),
        })
    })
}

fn extract_resume_after<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    options: &Object<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<Option<Vec<String>>, EngineError> {
    let val: Value<'js> = options
        .get("resumeAfter")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if val.is_undefined() {
        return Ok(None);
    }
    let list: Vec<String> = Vec::<String>::from_js(ctx, val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    Ok(Some(list))
}

fn extract_asks<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    options: &Object<'js>,
    host: &Rc<RefCell<H>>,
    recorded: &Rc<RefCell<RecordedModuleError>>,
) -> Result<BTreeMap<String, String>, EngineError> {
    let val: Value<'js> = options
        .get("asks")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
    if val.is_undefined() {
        return Ok(BTreeMap::new());
    }
    let Some(obj) = val.into_object() else {
        return Ok(BTreeMap::new());
    };
    let mut asks = BTreeMap::new();
    for entry in obj.props::<String, String>() {
        let (kind, label) = entry
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host, recorded))?;
        asks.insert(kind, label);
    }
    Ok(asks)
}
