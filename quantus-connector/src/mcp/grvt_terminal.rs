//! Dedicated 3-tool GRVT Builder Terminal JSON-RPC 2.0 MCP server (`GrvtTerminalMcpServer`).
//!
//! Kept completely separate from the 11-tool read-only [`crate::McpServer`]. All destructive order
//! submission paths default to `env: testnet` + `dry_run: true` and fail closed on prod/mainnet
//! requests, prod hosts, or when `ALLOW_REAL_ORDERS=1` is not enabled via [`GrvtTerminalOrderGate`].
use std::{
    fmt,
    io::{BufRead, Write},
};

use qb_types::{
    time::{Clock, Deadline},
    Secret,
};
use serde_json::{json, Value};

use crate::{
    adapters::grvt::{builder_terminal::GrvtBuilderTerminalOptIn, http::GrvtEndpointOverrides},
    mcp::{
        grvt_terminal_dispatch::dispatch_grvt_terminal_tool,
        protocol::{
            err_response_line, ok_response_line, parse_jsonrpc_request, JsonRpcRequest,
            McpRpcError, COMPATIBLE_PROTOCOL_VERSIONS, MCP_PROTOCOL_VERSION,
        },
        tools::{McpToolAnnotations, McpToolDescriptor},
    },
};

/// Environment variable that must equal exact `"1"` to permit testnet `dry_run: false` orders.
pub const GRVT_ALLOW_REAL_ORDERS_ENV: &str = "ALLOW_REAL_ORDERS";

/// Fail-closed order execution gate for `grvt_testnet_order_submit`.
///
/// Defaults strictly to `allow_real_orders: false`. Even when enabled, prod/mainnet targets remain
/// unconditionally blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GrvtTerminalOrderGate {
    allow_real_orders: bool,
}

impl GrvtTerminalOrderGate {
    /// Returns a closed gate rejecting every `dry_run: false` submission.
    pub const fn closed() -> Self {
        Self {
            allow_real_orders: false,
        }
    }

    /// Constructs a gate with an explicit flag (intended for loopback testnet integration tests).
    pub const fn with_allow_real_orders(allow_real_orders: bool) -> Self {
        Self { allow_real_orders }
    }

    /// Reads `ALLOW_REAL_ORDERS` via an injectable lookup closure without mutating process env.
    ///
    /// Only exact `"1"` enables testnet execution; missing or any other value stays closed.
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let allow = lookup(GRVT_ALLOW_REAL_ORDERS_ENV).is_some_and(|v| v.trim() == "1");
        Self {
            allow_real_orders: allow,
        }
    }

    /// Returns whether testnet `dry_run: false` submission is permitted by this gate.
    pub const fn allow_real_orders(&self) -> bool {
        self.allow_real_orders
    }
}

/// NDJSON JSON-RPC 2.0 MCP server exposing the 3 GRVT Builder Terminal tools.
pub struct GrvtTerminalMcpServer {
    endpoint_overrides: Option<GrvtEndpointOverrides>,
    order_gate: GrvtTerminalOrderGate,
    builder_opt_in: Option<GrvtBuilderTerminalOptIn>,
    testnet_api_key: Option<Secret<String>>,
}

impl fmt::Debug for GrvtTerminalMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtTerminalMcpServer")
            .field("has_endpoint_overrides", &self.endpoint_overrides.is_some())
            .field("order_gate", &self.order_gate)
            .field("has_builder_opt_in", &self.builder_opt_in.is_some())
            .field(
                "testnet_api_key",
                &self.testnet_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Default for GrvtTerminalMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl GrvtTerminalMcpServer {
    /// Creates a new server with a closed [`GrvtTerminalOrderGate`], builder OFF (`None`),
    /// and zero endpoint overrides.
    pub fn new() -> Self {
        Self {
            endpoint_overrides: None,
            order_gate: GrvtTerminalOrderGate::closed(),
            builder_opt_in: None,
            testnet_api_key: None,
        }
    }

    /// Configures loopback/test endpoint overrides (prod and non-loopback hosts fail closed).
    pub fn with_endpoint_overrides(mut self, overrides: GrvtEndpointOverrides) -> Self {
        self.endpoint_overrides = Some(overrides);
        self
    }

    /// Injects an explicit [`GrvtTerminalOrderGate`].
    pub fn with_order_gate(mut self, gate: GrvtTerminalOrderGate) -> Self {
        self.order_gate = gate;
        self
    }

    /// Injects a validated [`GrvtBuilderTerminalOptIn`]; unset defaults to `None` (OFF).
    pub fn with_builder_opt_in(mut self, opt_in: GrvtBuilderTerminalOptIn) -> Self {
        self.builder_opt_in = Some(opt_in);
        self
    }

    /// Configures an optional testnet API key for loopback authenticated order submission tests.
    pub fn with_testnet_api_key(mut self, api_key: Secret<String>) -> Self {
        self.testnet_api_key = Some(api_key);
        self
    }

    pub(crate) fn endpoint_overrides(&self) -> Option<&GrvtEndpointOverrides> {
        self.endpoint_overrides.as_ref()
    }

    pub(crate) const fn order_gate(&self) -> GrvtTerminalOrderGate {
        self.order_gate
    }

    pub(crate) fn builder_opt_in(&self) -> Option<&GrvtBuilderTerminalOptIn> {
        self.builder_opt_in.as_ref()
    }

    pub(crate) fn testnet_api_key(&self) -> Option<&Secret<String>> {
        self.testnet_api_key.as_ref()
    }

    /// Handles a single NDJSON JSON-RPC 2.0 line. Returns `None` for notifications.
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

    /// Runs a pure NDJSON JSON-RPC 2.0 session over injected `BufRead`/`Write`.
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
            "notifications/initialized" | "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": grvt_terminal_tools() })),
            "tools/call" => {
                dispatch_grvt_terminal_tool(self, req.params.as_ref(), clock, deadline).await
            }
            _ => Err(McpRpcError::method_not_found("mcp_method_not_found")),
        }
    }
}

/// Returns the 3 GRVT Builder Terminal MCP tool descriptors with accurate safety annotations.
pub fn grvt_terminal_tools() -> Vec<McpToolDescriptor> {
    vec![
        McpToolDescriptor {
            name: "grvt_funding_oi_read".to_owned(),
            description: "Read GRVT perpetual funding rate, open interest, mark price, and index price from /full/v1/ticker.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "instrument": { "type": "string" },
                    "env": { "type": "string", "enum": ["testnet"] },
                    "market_data_origin": { "type": "string" }
                },
                "required": ["instrument"],
                "additionalProperties": false
            }),
            annotations: McpToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        McpToolDescriptor {
            name: "grvt_builder_authorize_preview".to_owned(),
            description: "Offline preview and validation for GRVT /auth/builder/authorize payload, fee caps, and optional daily settlement summary.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["testnet", "prod"] },
                    "market_kind": { "type": "string", "enum": ["perp", "spot"] },
                    "main_account_id": { "type": "string" },
                    "builder_account_id": { "type": "string" },
                    "signer": { "type": "string" },
                    "fee_tenths_bp": { "type": "integer", "minimum": 0 },
                    "expiration_ns": { "type": "integer", "minimum": 1 },
                    "nonce": { "type": "integer", "minimum": 0 },
                    "settled_date_utc": { "type": "string" },
                    "fills": { "type": "array" }
                },
                "required": ["env", "market_kind", "main_account_id", "builder_account_id", "signer", "expiration_ns", "nonce"],
                "additionalProperties": false
            }),
            annotations: McpToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: false,
            },
        },
        McpToolDescriptor {
            name: "grvt_testnet_order_submit".to_owned(),
            description: "Build a GRVT testnet order preview (default dry_run: true). Prod/mainnet, prod hosts, and un-gated live submission fail closed.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["testnet"] },
                    "dry_run": { "type": "boolean" },
                    "instrument": { "type": "string" },
                    "sub_account_id": { "type": "string" },
                    "side": { "type": "string", "enum": ["buy", "sell"] },
                    "size": { "type": "string" },
                    "limit_price": { "type": "string" },
                    "builder_account_id": { "type": "string" },
                    "builder_fee_tenths_bp": { "type": "integer", "minimum": 0 },
                    "client_order_id": { "type": "string" },
                    "target_url": { "type": "string" }
                },
                "required": ["instrument", "sub_account_id", "side", "size"],
                "additionalProperties": false
            }),
            annotations: McpToolAnnotations {
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
                open_world_hint: true,
            },
        },
    ]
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
            Some(_) => return Err(McpRpcError::invalid_params("mcp_invalid_protocol_version")),
        },
        None if params.is_none() => MCP_PROTOCOL_VERSION,
        None => return Err(McpRpcError::invalid_params("mcp_params_must_be_object")),
    };
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false }
        },
        "serverInfo": {
            "name": "quantus-grvt-terminal-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "toolCount": 3,
            "defaultOrderDryRun": true
        }
    }))
}
