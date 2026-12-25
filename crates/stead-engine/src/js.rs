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
use rquickjs::module::Declared;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Error as QjsError, Exception,
    FromJs, Function, Module, Object, Value,
};
use serde_json::Value as JsonValue;

use crate::definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
use crate::modules::{ModuleError, STEAD_MODULE_NAME};
use crate::strip::{MappedStack, StackFrame};

const STEAD_MODULE_SOURCE: &str = include_str!("stead.js");
const WORKFLOW_BRAND_KEY: &str = "stead.workflow";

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
    fn take_module_error(&mut self) -> Option<ModuleError>;
    fn record_module_error(&mut self, err: ModuleError);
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

struct HostResolver<H> {
    host: Rc<RefCell<H>>,
}

impl<H: ModuleHost + 'static> Resolver for HostResolver<H> {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let mut host = self.host.borrow_mut();
        match host.resolve(base, name) {
            Ok(resolved) => Ok(resolved),
            Err(err) => {
                let message = err.to_string();
                host.record_module_error(err);
                Err(QjsError::new_resolving_message(base, name, message))
            }
        }
    }
}

struct HostLoader<H> {
    host: Rc<RefCell<H>>,
}

impl<H: ModuleHost + 'static> Loader for HostLoader<H> {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        if name == STEAD_MODULE_NAME {
            return Module::declare(ctx.clone(), STEAD_MODULE_NAME, STEAD_MODULE_SOURCE);
        }
        let source = {
            let mut host = self.host.borrow_mut();
            match host.load(name) {
                Ok(code) => code,
                Err(err) => {
                    let message = err.to_string();
                    host.record_module_error(err);
                    return Err(QjsError::new_loading_message(name, message));
                }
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

        let rt = AsyncRuntime::new().map_err(|err| EngineError::Runtime(err.to_string()))?;
        rt.set_loader(
            HostResolver {
                host: Rc::clone(&host),
            },
            HostLoader {
                host: Rc::clone(&host),
            },
        )
        .await;

        let ctx = AsyncContext::full(&rt)
            .await
            .map_err(|err| EngineError::Runtime(err.to_string()))?;

        let entry_owned = entry_path.to_owned();
        let host_for_eval = Rc::clone(&host);

        let eval_result = ctx
            .async_with(
                async |ctx| -> Result<Vec<WorkflowDefinition>, EngineError> {
                    let declared = Module::declare(ctx.clone(), entry_owned.as_str(), entry_source)
                        .catch(&ctx)
                        .map_err(|err| map_caught_error(&ctx, err, &host_for_eval))?;

                    let (evaluated, promise) = declared
                        .eval()
                        .catch(&ctx)
                        .map_err(|err| map_caught_error(&ctx, err, &host_for_eval))?;

                    promise
                        .into_future::<Value>()
                        .await
                        .catch(&ctx)
                        .map_err(|err| map_caught_error(&ctx, err, &host_for_eval))?;

                    extract_definitions(&ctx, &entry_owned, &evaluated, &host_for_eval)
                },
            )
            .await;

        let defs = match eval_result {
            Ok(inner) => inner?,
            Err(job_err) => {
                let err = ctx
                    .with(|ctx| match job_err.into_value(&ctx) {
                        Ok(val) => map_thrown_value(&ctx, val, &host),
                        Err(err) => EngineError::Runtime(err.to_string()),
                    })
                    .await;
                return Err(err);
            }
        };

        if let Err(job_err) = rt.idle().await {
            let err = ctx
                .with(|ctx| match job_err.into_value(&ctx) {
                    Ok(val) => map_thrown_value(&ctx, val, &host),
                    Err(err) => EngineError::Runtime(err.to_string()),
                })
                .await;
            return Err(err);
        }

        drop(ctx);
        drop(rt);
        Ok(defs)
    }
}

fn map_caught_error<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    err: CaughtError<'js>,
    host: &Rc<RefCell<H>>,
) -> EngineError {
    let recorded = host.borrow_mut().take_module_error();
    match err {
        CaughtError::Exception(exc) => {
            let js_err = exception_to_js_error(&exc, host);
            if let Some(module_err) = recorded
                && js_err.message.contains(&module_err.to_string())
            {
                return EngineError::Module(module_err);
            }
            EngineError::Script(js_err)
        }
        CaughtError::Value(val) => map_thrown_value_with_recorded(ctx, val, host, recorded),
        CaughtError::Error(err) => {
            if let Some(module_err) = recorded {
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
) -> EngineError {
    let recorded = host.borrow_mut().take_module_error();
    map_thrown_value_with_recorded(ctx, val, host, recorded)
}

fn map_thrown_value_with_recorded<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    host: &Rc<RefCell<H>>,
    recorded: Option<ModuleError>,
) -> EngineError {
    if let Some(obj) = val.as_object()
        && let Some(exc) = Exception::from_object(obj.clone())
    {
        let js_err = exception_to_js_error(&exc, host);
        if let Some(module_err) = recorded
            && js_err.message.contains(&module_err.to_string())
        {
            return EngineError::Module(module_err);
        }
        return EngineError::Script(js_err);
    }
    let message = Coerced::<String>::from_js(ctx, val.clone())
        .map(|s| s.0)
        .unwrap_or_else(|_| format!("{val:?}"));
    if let Some(module_err) = recorded
        && message.contains(&module_err.to_string())
    {
        return EngineError::Module(module_err);
    }
    EngineError::Script(JsError {
        name: None,
        message,
        stack: String::new(),
        frames: Vec::new(),
    })
}

fn exception_to_js_error<H: ModuleHost>(exc: &Exception<'_>, host: &Rc<RefCell<H>>) -> JsError {
    let name = exc
        .as_object()
        .get::<_, Option<Coerced<String>>>("name")
        .ok()
        .flatten()
        .map(|s| s.0);
    let message = exc.message().unwrap_or_default();
    let raw_stack = exc.stack().unwrap_or_default();
    let mapped = host.borrow().remap_stack(&raw_stack);
    JsError {
        name,
        message,
        stack: mapped.stack,
        frames: mapped.frames,
    }
}

fn extract_definitions<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    entry_path: &str,
    module: &Module<'js, rquickjs::module::Evaluated>,
    host: &Rc<RefCell<H>>,
) -> Result<Vec<WorkflowDefinition>, EngineError> {
    let ns = module
        .namespace()
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;

    let has_default = ns
        .contains_key("default")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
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
        .map_err(|err| map_caught_error(ctx, err, host))?;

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

    let brand = workflow_brand_symbol(ctx, host)?;

    let items: Vec<Value<'js>> = if let Some(arr) = default_val.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for idx in 0..arr.len() {
            let item: Value<'js> = arr
                .get(idx)
                .catch(ctx)
                .map_err(|err| map_caught_error(ctx, err, host))?;
            out.push(item);
        }
        out
    } else {
        vec![default_val]
    };

    let mut definitions = Vec::with_capacity(items.len());
    for item in items {
        definitions.push(decode_workflow_definition(
            ctx, entry_path, item, &brand, host,
        )?);
    }

    Ok(definitions)
}

fn workflow_brand_symbol<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    host: &Rc<RefCell<H>>,
) -> Result<Value<'js>, EngineError> {
    let symbol_ctor: Object<'js> = ctx
        .globals()
        .get("Symbol")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    let for_fn: Function<'js> = symbol_ctor
        .get("for")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    for_fn
        .call((WORKFLOW_BRAND_KEY,))
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))
}

fn decode_workflow_definition<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    entry_path: &str,
    value: Value<'js>,
    brand: &Value<'js>,
    host: &Rc<RefCell<H>>,
) -> Result<WorkflowDefinition, EngineError> {
    let Some(obj) = value.into_object() else {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefaultExport {
                entry: entry_path.to_owned(),
                reason: "export default entries must be created with workflow()".to_owned(),
            },
        ));
    };

    let is_branded: Option<bool> = obj
        .get(brand.clone())
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    if is_branded != Some(true) {
        return Err(EngineError::Definition(
            DefinitionError::InvalidDefaultExport {
                entry: entry_path.to_owned(),
                reason: "export default entries must be created with workflow()".to_owned(),
            },
        ));
    }

    let name: String = obj
        .get("name")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    let options: Object<'js> = obj
        .get("options")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;

    let payload = extract_optional_schema(ctx, entry_path, &options, "payload", host)?;
    let returns = extract_optional_schema(ctx, entry_path, &options, "returns", host)?;
    let triggers = extract_triggers(ctx, entry_path, &options, host)?;
    let resume_after = extract_resume_after(ctx, &options, host)?;
    let asks = extract_asks(ctx, &options, host)?;
    let concurrency: Option<u32> = options
        .get("concurrency")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    let on_end_val: Value<'js> = options
        .get("onEnd")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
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
) -> Result<Option<JsonValue>, EngineError> {
    let val: Value<'js> = options
        .get(key)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    if val.is_undefined() {
        return Ok(None);
    }

    let schema_val = if let Some(obj) = val.as_object() {
        let to_json_val: Value<'js> = obj
            .get("toJSONSchema")
            .catch(ctx)
            .map_err(|err| map_caught_error(ctx, err, host))?;
        if let Some(to_json_fn) = to_json_val.into_function() {
            to_json_fn
                .call::<_, Value<'js>>((rquickjs::function::This(obj.clone()),))
                .catch(ctx)
                .map_err(|err| map_caught_error(ctx, err, host))?
        } else {
            val
        }
    } else {
        val
    };

    let Some(json_str) = ctx
        .json_stringify(schema_val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?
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
) -> Result<Vec<TriggerSpec>, EngineError> {
    let val: Value<'js> = options
        .get("triggers")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    if val.is_undefined() {
        return Ok(Vec::new());
    }
    let Some(json_str) = ctx
        .json_stringify(val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?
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
) -> Result<Option<Vec<String>>, EngineError> {
    let val: Value<'js> = options
        .get("resumeAfter")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    if val.is_undefined() {
        return Ok(None);
    }
    let list: Vec<String> = Vec::<String>::from_js(ctx, val)
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
    Ok(Some(list))
}

fn extract_asks<'js, H: ModuleHost>(
    ctx: &Ctx<'js>,
    options: &Object<'js>,
    host: &Rc<RefCell<H>>,
) -> Result<BTreeMap<String, String>, EngineError> {
    let val: Value<'js> = options
        .get("asks")
        .catch(ctx)
        .map_err(|err| map_caught_error(ctx, err, host))?;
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
            .map_err(|err| map_caught_error(ctx, err, host))?;
        asks.insert(kind, label);
    }
    Ok(asks)
}
