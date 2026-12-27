//! Strictly read-only JSON-RPC 2.0 MCP server with injectable `BufRead`/`Write` transport.
use std::io::{BufRead, Write};

use qb_types::time::{Clock, Deadline};
use serde_json::{json, Value};

use crate::{
    core::ReadOnly,
    mcp::{
        policy::{McpPolicyPort, McpReadMode},
        prompts::{registered_prompts, render_prompt},
        protocol::{
            err_response_line, ok_response_line, parse_jsonrpc_request, JsonRpcRequest,
            McpRpcError, COMPATIBLE_PROTOCOL_VERSIONS, MCP_PROTOCOL_VERSION,
        },
        tools::registered_tools,
        tools_dispatch::dispatch_tool_call,
    },
    Broker,
};

/// Unified read-only MCP server across all 8 default venues.
///
/// Only holds a private `Broker<ReadOnly>`, a live [`McpPolicyPort`], and a non-live
/// [`McpReadMode`]; zero write operations exist on this type or its JSON-RPC surface.
#[derive(Debug)]
pub struct McpServer<P: McpPolicyPort> {
    broker: Broker<ReadOnly>,
    policy: P,
    default_mode: McpReadMode,
}

impl<P: McpPolicyPort> McpServer<P> {
    /// Creates a new strictly read-only MCP server defaulting to [`McpReadMode::Demo`].
    pub fn new(broker: Broker<ReadOnly>, policy: P) -> Self {
        Self {
            broker,
            policy,
            default_mode: McpReadMode::Demo,
        }
    }

    /// Configures the default non-live [`McpReadMode`] used when a tool call omits `mode`.
    pub fn with_default_mode(mut self, mode: McpReadMode) -> Self {
        self.default_mode = mode;
        self
    }

    /// Handles a single NDJSON JSON-RPC 2.0 line. Returns `None` for notifications such as
    /// `notifications/initialized`, and `Some(json_line)` for every request or parse error.
    pub async fn handle_jsonrpc_line<C: Clock + ?Sized>(
        &self,
        line: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let req = match parse_jsonrpc_request(trimmed) {
            Ok(req) => req,
            Err((id, err)) => return Some(err_response_line(id, &err)),
        };
        if req.method == "notifications/initialized" && req.id.is_none() {
            return None;
        }
        if req.id.is_none() && req.method.starts_with("notifications/") {
            return None;
        }
        let response_id = req.id.clone().unwrap_or(Value::Null);
        let outcome = self.dispatch_method(&req, clock, deadline).await;
        req.id.as_ref()?;
        Some(match outcome {
            Ok(result) => ok_response_line(response_id, result),
            Err(err) => err_response_line(response_id, &err),
        })
    }

    /// Runs a pure, stdout/stderr-free NDJSON JSON-RPC 2.0 session over injected `BufRead`/`Write`.
    pub async fn serve_jsonrpc<R, W, C>(
        &self,
        mut reader: R,
        mut writer: W,
        clock: &C,
        deadline: Deadline,
    ) -> std::io::Result<()>
    where
        R: BufRead,
        W: Write,
        C: Clock + ?Sized,
    {
        let mut line = String::new();
        loop {
            line.clear();
            let read_bytes = reader.read_line(&mut line)?;
            if read_bytes == 0 {
                break;
            }
            if let Some(reply) = self.handle_jsonrpc_line(&line, clock, deadline).await {
                writer.write_all(reply.as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    async fn dispatch_method<C: Clock + ?Sized>(
        &self,
        req: &JsonRpcRequest,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Value, McpRpcError> {
        match req.method.as_str() {
            "initialize" => handle_initialize(req.params.as_ref()),
            "notifications/initialized" => Ok(json!({})),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": registered_tools() })),
            "tools/call" => {
                dispatch_tool_call(
                    &self.broker,
                    &self.policy,
                    self.default_mode,
                    req.params.as_ref(),
                    clock,
                    deadline,
                )
                .await
            }
            "prompts/list" => Ok(json!({ "prompts": registered_prompts() })),
            "prompts/get" => handle_prompts_get(req.params.as_ref()),
            _ => Err(McpRpcError::method_not_found("mcp_method_not_found")),
        }
    }
}

fn handle_initialize(params: Option<&Value>) -> Result<Value, McpRpcError> {
    let version = match params.and_then(Value::as_object) {
        Some(obj) => match obj.get("protocolVersion") {
            None | Some(Value::Null) => MCP_PROTOCOL_VERSION,
            Some(Value::String(requested)) => {
                if COMPATIBLE_PROTOCOL_VERSIONS.contains(&requested.as_str()) {
                    requested.as_str()
                } else {
                    MCP_PROTOCOL_VERSION
                }
            }
            Some(_) => {
                return Err(McpRpcError::invalid_params("mcp_invalid_protocol_version"));
            }
        },
        None if params.is_none() => MCP_PROTOCOL_VERSION,
        None => return Err(McpRpcError::invalid_params("mcp_params_must_be_object")),
    };
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false },
            "prompts": { "listChanged": false }
        },
        "serverInfo": {
            "name": "quantus-connector-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "readOnly": true,
            "writeToolsRegistered": 0
        }
    }))
}

fn handle_prompts_get(params: Option<&Value>) -> Result<Value, McpRpcError> {
    let Some(obj) = params.and_then(Value::as_object) else {
        return Err(McpRpcError::invalid_params("mcp_params_must_be_object"));
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(McpRpcError::invalid_params("mcp_missing_prompt_name"));
    };
    render_prompt(name, obj.get("arguments"))
}
