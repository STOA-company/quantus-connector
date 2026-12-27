//! Dedicated Hyperliquid Builder Terminal MCP server (`hl_funding_oi_read`,
//! `hl_approve_builder_fee_preview`, `hl_testnet_order_submit`).
//!
//! Kept strictly separate from the 11-tool read-only [`crate::McpServer`] so existing read-only
//! guarantees and `compile_fail` doctests remain untouched.
use std::{
    io::{BufRead, Write},
    net::IpAddr,
};

use qb_types::time::{Clock, Deadline};
use serde_json::{json, Value};

use crate::{
    adapters::hyperliquid::{
        env::{HlConfig, HlEnv, HlFeatureGate},
        http::HlHttpClient,
        read::HlAdapter,
    },
    core::{normalize_origin, ConnectorError},
    mcp::{
        hl_terminal_dispatch::dispatch_hl_terminal_tool,
        protocol::{
            err_response_line, ok_response_line, parse_jsonrpc_request, JsonRpcRequest,
            McpRpcError, COMPATIBLE_PROTOCOL_VERSIONS, MCP_PROTOCOL_VERSION,
        },
        tools::{McpToolAnnotations, McpToolDescriptor},
    },
};

/// Tool names exposed by [`HlTerminalMcpServer`].
pub const HL_TERMINAL_TOOLS: [&str; 3] = [
    "hl_funding_oi_read",
    "hl_approve_builder_fee_preview",
    "hl_testnet_order_submit",
];

/// Fail-closed gate controlling whether real/mainnet orders are permitted (`false` by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HlTerminalOrderGate {
    pub allow_real_orders: bool,
}

impl HlTerminalOrderGate {
    /// Fail-closed default: real orders disabled.
    pub const fn disabled() -> Self {
        Self {
            allow_real_orders: false,
        }
    }

    /// Strict env parser: only exact `"1"` enables `ALLOW_REAL_ORDERS`.
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let allowed = lookup("ALLOW_REAL_ORDERS").is_some_and(|v| v.trim() == "1");
        Self {
            allow_real_orders: allowed,
        }
    }
}

/// Configuration for [`HlTerminalMcpServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlTerminalMcpConfig {
    pub env: HlEnv,
    pub base_url_override: Option<String>,
    pub allow_approved_external_hosts: bool,
    pub order_gate: HlTerminalOrderGate,
}

impl HlTerminalMcpConfig {
    /// Creates a fail-closed config (no external hosts, `allow_real_orders = false`).
    pub const fn new(env: HlEnv) -> Self {
        Self {
            env,
            base_url_override: None,
            allow_approved_external_hosts: false,
            order_gate: HlTerminalOrderGate::disabled(),
        }
    }

    pub fn with_base_url_override(mut self, origin: impl Into<String>) -> Self {
        self.base_url_override = Some(origin.into());
        self
    }

    pub const fn with_approved_external_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_hosts = allow;
        self
    }

    pub const fn with_order_gate(mut self, gate: HlTerminalOrderGate) -> Self {
        self.order_gate = gate;
        self
    }
}

/// Dedicated NDJSON JSON-RPC 2.0 MCP server for Hyperliquid Builder Terminal operations.
#[derive(Debug)]
pub struct HlTerminalMcpServer {
    pub(crate) info_adapter: HlAdapter,
    pub(crate) testnet_http: Option<HlHttpClient>,
    pub(crate) order_gate: HlTerminalOrderGate,
    pub(crate) configured_env: HlEnv,
    pub(crate) bound_origin: String,
    pub(crate) bound_is_loopback: bool,
}

impl HlTerminalMcpServer {
    /// Constructs a new Hyperliquid terminal MCP server.
    pub fn new(config: HlTerminalMcpConfig) -> Result<Self, ConnectorError> {
        let mut hl_cfg = HlConfig::new(config.env)
            .with_feature_gate(HlFeatureGate::read_only_enabled())
            .with_approved_external_read_hosts(config.allow_approved_external_hosts);
        if let Some(ref origin) = config.base_url_override {
            hl_cfg = hl_cfg.with_base_url_override(origin);
        }
        let info_adapter = HlAdapter::new(hl_cfg)?;
        let bound_origin = match config.base_url_override.as_deref() {
            Some(raw) => normalize_origin(raw, "/info")?,
            None => config.env.api_origin().to_owned(),
        };
        let bound_is_loopback = origin_is_loopback(&bound_origin);
        let testnet_http =
            if config.env == HlEnv::Testnet && !origin_matches_mainnet_host(&bound_origin) {
                Some(HlHttpClient::new(
                    HlEnv::Testnet,
                    config.base_url_override.as_deref(),
                    config.allow_approved_external_hosts,
                )?)
            } else {
                None
            };
        Ok(Self {
            info_adapter,
            testnet_http,
            order_gate: config.order_gate,
            configured_env: config.env,
            bound_origin,
            bound_is_loopback,
        })
    }

    /// Handles a single NDJSON JSON-RPC 2.0 line.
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

    /// Runs an NDJSON JSON-RPC 2.0 session over injected `BufRead`/`Write`.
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
            "tools/list" => Ok(json!({ "tools": registered_hl_terminal_tools() })),
            "tools/call" => {
                dispatch_hl_terminal_tool(self, req.params.as_ref(), clock, deadline).await
            }
            _ => Err(McpRpcError::method_not_found("mcp_method_not_found")),
        }
    }
}

/// Returns the 3 Hyperliquid terminal MCP tool descriptors.
pub fn registered_hl_terminal_tools() -> Vec<McpToolDescriptor> {
    vec![
        McpToolDescriptor {
            name: "hl_funding_oi_read".to_owned(),
            description: "Read Hyperliquid funding rate, open interest, mark/mid/oracle prices, and day notional volume via HlAdapter::meta_and_asset_ctxs.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "coin": { "type": "string", "description": "Optional perp coin ticker (e.g. BTC)" },
                    "include_all": { "type": "boolean", "description": "When coin is omitted, return all non-delisted coins instead of the default symbols" }
                },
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
            name: "hl_approve_builder_fee_preview".to_owned(),
            description: "Offline EIP-712 ApproveBuilderFee typed-data preview, cap check, and sub-builder 5-slot validation (zero HTTP, zero signing).".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["testnet", "mainnet"] },
                    "market_kind": { "type": "string", "enum": ["perp", "spot"] },
                    "builder_address": { "type": "string" },
                    "fee_tenths_bp": { "type": "integer", "minimum": 0 },
                    "nonce": { "type": "integer", "minimum": 1 },
                    "sub_builders": { "type": "array", "maxItems": 5 }
                },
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
            name: "hl_testnet_order_submit".to_owned(),
            description: "Testnet-only order wire/builder preview (default dry_run=true) and guarded testnet /exchange submit. Mainnet is fail-closed blocked without ALLOW_REAL_ORDERS=1.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["testnet", "mainnet"] },
                    "dry_run": { "type": "boolean" },
                    "target_host": { "type": "string" },
                    "base_url": { "type": "string" },
                    "asset": { "type": "integer", "minimum": 0 },
                    "coin": { "type": "string" },
                    "is_buy": { "type": "boolean" },
                    "limit_px": { "type": "string" },
                    "size": { "type": "string" },
                    "reduce_only": { "type": "boolean" },
                    "tif": { "type": "string", "enum": ["Alo", "Ioc", "Gtc"] },
                    "cloid": { "type": "string" },
                    "nonce": { "type": "integer", "minimum": 1 },
                    "builder_address": { "type": "string" },
                    "fee_tenths_bp": { "type": "integer", "minimum": 1 },
                    "max_fee_tenths_bp": { "type": "integer", "minimum": 1 },
                    "sub_builders": { "type": "array", "maxItems": 5 },
                    "signature": { "type": "object" }
                },
                "required": ["asset", "is_buy", "limit_px", "size"],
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
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "quantus-hl-terminal-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "readOnly": false,
            "terminalToolsRegistered": HL_TERMINAL_TOOLS.len()
        }
    }))
}

pub(crate) fn extract_origin_host(raw: &str) -> &str {
    let trimmed = raw.trim();
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed.split(']').next().unwrap_or(bracketed);
    }
    authority.split(':').next().unwrap_or(authority)
}

pub(crate) fn origin_matches_mainnet_host(raw: &str) -> bool {
    extract_origin_host(raw).eq_ignore_ascii_case(HlEnv::Mainnet.allowed_host())
}

pub(crate) fn origin_is_loopback(raw: &str) -> bool {
    extract_origin_host(raw)
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}
