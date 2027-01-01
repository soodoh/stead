//! Steady's caller-bound MCP server (`stead`), served over each Thread's holder link relay
//! (ADR 0012).
//!
//! - [`link`]: versioned link-frame envelope for `tools/call`, `tools_listed`, and `tools_cache`;
//! - [`policy`]: pure call-policy rules (tool kinds, caller liveness, Thread origin, approval
//!   capping, plan mode and delegation depth);
//! - [`registry`]: tool definitions, annotations, `_meta` always-load marks and size limits;
//! - [`result`]: shared 8 KB UTF-8 result cap and `offset` paging helper;
//! - [`shim`]: the `steady mcp` stdio MCP shim backed by the holder's link relay;
//! - [`tools`]: the ten v1 tool declarations and profile summary formatting.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use crate::connections::Clock;
use crate::database::Database;
use crate::paths::Paths;
use crate::profile::ProfileSource;
use crate::upgrade::Upgrader;
use crate::worktrees::Worktrees;

pub mod link;
pub mod policy;
pub mod registry;
pub mod result;
pub mod shim;
pub mod tools;

use link::ServerMessage;
use policy::{CallerContext, PolicyDecision, PolicyRequest, ThreadOrigin, ToolKind, WriteCap};
use registry::ToolRegistry;
use result::{MAX_RESULT_BYTES, ToolResult, enforce_limit};
use tools::ProfileSummary;

/// Name of Steady's MCP server as registered with every Harness.
pub const SERVER_NAME: &str = "stead";

/// MCP protocol version advertised in Steady's `initialize` result.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;

/// Steady daemon services passed to MCP tool handlers when invoked inside a running Steady.
#[derive(Clone)]
pub struct CallServices {
    /// Steady's database.
    pub database: Arc<Database>,
    /// Steady's clock.
    pub clock: Clock,
    /// Steady's directories and file paths.
    pub paths: Paths,
    /// Current Harness profiles.
    pub profiles: ProfileSource,
    /// Holds off upgrades while a handler runs a subprocess or Worktree operation.
    pub upgrader: Arc<Upgrader>,
    /// Worktree manager.
    pub worktrees: Arc<Worktrees>,
}

/// Caller-bound context supplied to every MCP tool handler after policy approves the call.
pub struct CallContext {
    /// Calling Thread id, bound strictly from the holder connection.
    pub thread_id: ThreadId,
    /// Policy attributes observed for the calling Thread.
    pub caller: CallerContext,
    /// For [`ToolKind::Write`] tools, the maximum approval level and plan mode permitted.
    pub write_cap: Option<WriteCap>,
    /// Deadline from the link frame.
    pub deadline: Timestamp,
    /// Set to `true` when Steady or the Thread's runner is stopping.
    pub stopping: Arc<AtomicBool>,
    /// Daemon services, present whenever invoked inside a running Steady.
    pub services: Option<CallServices>,
}

/// Parameters for one incoming MCP `tools/call` forwarded over a Thread's holder relay.
pub struct IncomingCall {
    /// Calling Thread id, bound strictly from the holder connection.
    pub thread_id: ThreadId,
    /// Deadline from the link frame; Steady never starts a call at or after this moment.
    pub deadline: Timestamp,
    /// Raw MCP JSON-RPC 2.0 `tools/call` request, unchanged.
    pub request: Value,
    /// Set to `true` when Steady or the Thread's runner is stopping.
    pub stopping: Arc<AtomicBool>,
    /// Daemon services, present whenever invoked inside a running Steady.
    pub services: Option<CallServices>,
}

/// Steady's caller-bound MCP server.
///
/// Safe to share across runner threads (`Send + Sync`), allowing concurrent read-only tool
/// invocations to execute in parallel.
#[derive(Clone)]
pub struct McpServer {
    registry: ToolRegistry,
}

impl Default for McpServer {
    fn default() -> Self {
        Self::v1()
    }
}

impl McpServer {
    /// Creates an MCP server registered with all ten v1 tools.
    pub fn v1() -> Self {
        Self {
            registry: tools::v1_registry(),
        }
    }

    /// Creates an MCP server with a custom [`ToolRegistry`].
    pub fn with_registry(registry: ToolRegistry) -> Self {
        Self { registry }
    }

    /// Borrows the server's tool registry.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Builds the MCP `initialize` `result` object for the `stead` server.
    pub fn initialize_result(&self) -> Value {
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {
                    "listChanged": true
                }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
            }
        })
    }

    /// Builds a [`ServerMessage::ToolsCache`] carrying `initialize` and `tools/list` results for a
    /// Thread of `origin` given the currently available `profiles`.
    pub fn tools_cache(&self, origin: ThreadOrigin, profiles: &[ProfileSummary]) -> ServerMessage {
        ServerMessage::ToolsCache {
            initialize: self.initialize_result(),
            tools_list: self.registry.tools_list_result(origin, profiles),
        }
    }

    /// Handles one forwarded MCP JSON-RPC `tools/call` request for `call.thread_id` (bound
    /// strictly from its holder connection).
    ///
    /// Checks `call.stopping` and `call.deadline` before loading the caller and again right before
    /// invoking the handler, evaluates the pure call policy against the caller returned by
    /// `load_caller`, ignores unknown arguments, and caps every returned result to
    /// [`MAX_RESULT_BYTES`] bytes of UTF-8.
    pub fn handle_call(
        &self,
        call: IncomingCall,
        clock: &Clock,
        load_caller: impl FnOnce(&ThreadId) -> Result<Option<CallerContext>, String>,
    ) -> ServerMessage {
        let IncomingCall {
            thread_id,
            deadline,
            request,
            stopping,
            services,
        } = call;

        let ParsedCall {
            id,
            name,
            arguments,
        } = match parse_tools_call(request) {
            Ok(parsed) => parsed,
            Err(response) => return ServerMessage::ToolsCallResponse { response },
        };

        if stopping.load(Ordering::Acquire) {
            return tool_error_response(id, "Calling Harness is stopping; tool was not started.");
        }

        if clock() >= deadline {
            return tool_error_response(id, "Call deadline has passed; tool was not started.");
        }

        let Some(tool) = self.registry.get(&name) else {
            return ServerMessage::ToolsCallResponse {
                response: jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    format!("Unknown tool: `{name}`"),
                ),
            };
        };

        let caller = match load_caller(&thread_id) {
            Ok(Some(caller)) => caller,
            Ok(None) => return tool_error_response(id, "Calling Thread no longer exists."),
            Err(err) => {
                return tool_error_response(id, format!("Cannot load calling Thread: {err}"));
            }
        };

        let write = match tool.kind {
            ToolKind::Write => tool.extract_write_intent(&arguments),
            ToolKind::OwnRecords | ToolKind::Read => Default::default(),
        };

        let policy_request = PolicyRequest {
            tool_name: tool.name.clone(),
            kind: tool.kind,
            visibility: tool.visibility,
            caller,
            write,
        };

        let cap = match policy::evaluate(&policy_request) {
            PolicyDecision::Allow { cap } => cap,
            PolicyDecision::Refuse { reason, .. } => return tool_error_response(id, reason),
        };

        if stopping.load(Ordering::Acquire) {
            return tool_error_response(id, "Calling Harness is stopping; tool was not started.");
        }

        if clock() >= deadline {
            return tool_error_response(id, "Call deadline has passed; tool was not started.");
        }

        let ctx = CallContext {
            thread_id,
            caller,
            write_cap: cap,
            deadline,
            stopping,
            services,
        };
        let raw = tool.handler.call(&ctx, Value::Object(arguments));
        let bounded = enforce_limit(raw, MAX_RESULT_BYTES);
        ServerMessage::ToolsCallResponse {
            response: json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": bounded.to_json(),
            }),
        }
    }
}

struct ParsedCall {
    id: Value,
    name: String,
    arguments: Map<String, Value>,
}

fn parse_tools_call(request: Value) -> Result<ParsedCall, Value> {
    let Some(mut obj) = request.as_object().cloned() else {
        return Err(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "JSON-RPC request must be an object",
        ));
    };

    let Some(id) = obj.remove("id") else {
        return Err(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "JSON-RPC request is missing `id`",
        ));
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(jsonrpc_error(
            id,
            JSONRPC_INVALID_REQUEST,
            "JSON-RPC `jsonrpc` must be \"2.0\"",
        ));
    }

    match obj.get("method").and_then(Value::as_str) {
        Some("tools/call") => {}
        Some(other) => {
            return Err(jsonrpc_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("Unsupported MCP method over link relay: `{other}`"),
            ));
        }
        None => {
            return Err(jsonrpc_error(
                id,
                JSONRPC_INVALID_REQUEST,
                "JSON-RPC request is missing `method`",
            ));
        }
    }

    let Some(params) = obj.remove("params").and_then(|v| match v {
        Value::Object(map) => Some(map),
        _ => None,
    }) else {
        return Err(jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "`tools/call` requires a `params` object",
        ));
    };

    let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Err(jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "`tools/call` requires a non-empty string `params.name`",
        ));
    };

    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "`tools/call` `params.arguments` must be an object",
            ));
        }
    };

    Ok(ParsedCall {
        id,
        name,
        arguments,
    })
}

/// Builds a JSON-RPC 2.0 MCP tool-error response for `id`, enforcing [`MAX_RESULT_BYTES`].
pub fn tool_error_response(id: Value, reason: impl Into<String>) -> ServerMessage {
    let result = enforce_limit(ToolResult::error(reason), MAX_RESULT_BYTES);
    ServerMessage::ToolsCallResponse {
        response: json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result.to_json(),
        }),
    }
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}
