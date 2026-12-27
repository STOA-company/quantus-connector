//! Real-time MCP policy port, non-live read mode type, and recursive input key blocking.
use std::fmt;

use qb_types::time::{Clock, UtcInstant};
use serde::Serialize;
use serde_json::Value;

use crate::{
    core::{is_clean_text, Mode, Venue},
    mcp::protocol::McpRpcError,
};

/// Forbidden tool argument keys rejected recursively before any policy/network step.
pub const FORBIDDEN_ARGUMENT_KEYS: &[&str] = &[
    "url",
    "base_url",
    "endpoint",
    "host",
    "api_key",
    "secret",
    "token",
    "access_token",
    "password",
    "account_no",
    "account_number",
    "allow_orders",
    "dry_run",
    "write",
    "permit",
    "intent_id",
];

/// Write-capable tool names refused immediately with `read_only_write_forbidden` (zero HTTP calls).
pub(crate) const FORBIDDEN_WRITE_TOOLS: &[&str] = &[
    "place_order",
    "cancel_order",
    "modify_order",
    "amend_order",
    "create_order",
    "submit_order",
    "delete_order",
    "cancel_all_orders",
    "close_position",
    "set_leverage",
    "set_margin_mode",
    "transfer",
    "withdraw",
];

const ALLOWED_MODE_ALIASES: &[(&str, McpReadMode)] =
    &[("demo", McpReadMode::Demo), ("paper", McpReadMode::Paper)];

const FORBIDDEN_LIVE_MODE_ALIASES: &[&str] = &["live", "prod", "real"];

/// Read-only MCP execution profile structurally excluding `Mode::Live`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpReadMode {
    Demo,
    Paper,
}

impl McpReadMode {
    /// Converts this verified non-live MCP read mode into a connector [`Mode`].
    pub const fn to_mode(self) -> Mode {
        match self {
            Self::Demo => Mode::Demo,
            Self::Paper => Mode::Paper,
        }
    }

    /// Canonical lowercase wire label for JSON responses.
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Demo => "demo",
            Self::Paper => "paper",
        }
    }

    /// Parses an optional MCP mode string, defaulting to `default_mode` when absent.
    pub fn parse_optional(raw: Option<&str>, default_mode: Self) -> Result<Self, McpRpcError> {
        let Some(text) = raw else {
            return Ok(default_mode);
        };
        let trimmed = text.trim();
        if let Some((_, mode)) = ALLOWED_MODE_ALIASES
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(trimmed))
        {
            return Ok(*mode);
        }
        if FORBIDDEN_LIVE_MODE_ALIASES
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(trimmed))
        {
            return Err(McpRpcError::policy_rejected("mcp_live_mode_forbidden"));
        }
        Err(McpRpcError::invalid_params("mcp_invalid_mode"))
    }
}

/// Real-time read-only MCP policy snapshot evaluated on every `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPolicySnapshot {
    pub allowed_venues: Vec<Venue>,
    pub allowed_account_refs: Vec<String>,
    pub revoked: bool,
    pub expires_at: Option<UtcInstant>,
    pub policy_generation: u64,
}

/// Failure returned by [`McpPolicyPort::current_policy`] when policy state cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPolicyError {
    pub reason: String,
}

impl McpPolicyError {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for McpPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MCP policy unavailable: {}", self.reason)
    }
}

impl std::error::Error for McpPolicyError {}

/// Live policy port queried on every `tools/call` so revocations and expirations take immediate effect.
pub trait McpPolicyPort: Send + Sync {
    fn current_policy(&self) -> Result<McpPolicySnapshot, McpPolicyError>;
}

/// Convenience immutable [`McpPolicyPort`] backed by a fixed [`McpPolicySnapshot`].
#[derive(Debug, Clone)]
pub struct StaticMcpPolicy {
    snapshot: McpPolicySnapshot,
}

impl StaticMcpPolicy {
    pub fn new(snapshot: McpPolicySnapshot) -> Self {
        Self { snapshot }
    }
}

impl McpPolicyPort for StaticMcpPolicy {
    fn current_policy(&self) -> Result<McpPolicySnapshot, McpPolicyError> {
        Ok(self.snapshot.clone())
    }
}

/// Returns `true` if `tool_name` is a known write-capable operation blocked on read-only MCP.
pub(crate) fn is_forbidden_write_tool(tool_name: &str) -> bool {
    let trimmed = tool_name.trim();
    FORBIDDEN_WRITE_TOOLS
        .iter()
        .any(|name| name.eq_ignore_ascii_case(trimmed))
}

/// Recursively inspects a JSON value and rejects any object containing a forbidden argument key.
pub(crate) fn reject_forbidden_argument_keys(value: &Value) -> Result<(), McpRpcError> {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                if FORBIDDEN_ARGUMENT_KEYS
                    .iter()
                    .any(|forbidden| key.eq_ignore_ascii_case(forbidden))
                {
                    return Err(McpRpcError::invalid_params(format!(
                        "mcp_forbidden_argument_key:{key}"
                    )));
                }
                reject_forbidden_argument_keys(nested)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_forbidden_argument_keys(item)?;
            }
            Ok(())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok(()),
    }
}

/// Queries the live policy port and verifies that policy is not unavailable, revoked, or expired.
pub(crate) fn load_active_policy<P, C>(
    policy: &P,
    clock: &C,
) -> Result<(McpPolicySnapshot, UtcInstant), McpRpcError>
where
    P: McpPolicyPort + ?Sized,
    C: Clock + ?Sized,
{
    let now = clock
        .now()
        .map_err(|_| McpRpcError::policy_rejected("mcp_clock_unavailable"))?;
    let snapshot = policy.current_policy().map_err(|err| {
        McpRpcError::policy_rejected(format!("mcp_policy_unavailable:{}", err.reason))
    })?;
    if snapshot.revoked {
        return Err(McpRpcError::policy_rejected("mcp_policy_revoked"));
    }
    if let Some(expires_at) = snapshot.expires_at {
        if expires_at.utc() <= now.utc() {
            return Err(McpRpcError::policy_rejected("mcp_policy_expired"));
        }
    }
    Ok((snapshot, now))
}

/// Authorizes a single read scope `(venue, account_ref, mode)` against the verified active policy.
pub(crate) fn authorize_read_scope(
    policy: &McpPolicySnapshot,
    venue: Venue,
    requested_account_ref: Option<&str>,
    mode: Mode,
) -> Result<String, McpRpcError> {
    if mode == Mode::Live {
        return Err(McpRpcError::policy_rejected("mcp_live_mode_forbidden"));
    }
    if !policy.allowed_venues.contains(&venue) {
        return Err(McpRpcError::policy_rejected("mcp_venue_not_allowed"));
    }
    resolve_allowed_account_ref(policy, requested_account_ref)
}

/// Validates an explicit `account_ref` against `policy.allowed_account_refs`, or resolves the sole
/// allowed account reference when omitted unambiguously.
pub(crate) fn resolve_allowed_account_ref(
    policy: &McpPolicySnapshot,
    requested_account_ref: Option<&str>,
) -> Result<String, McpRpcError> {
    match requested_account_ref {
        Some(raw) => {
            if !is_clean_text(raw) {
                return Err(McpRpcError::invalid_params("mcp_invalid_account_ref"));
            }
            if !policy.allowed_account_refs.iter().any(|a| a == raw) {
                return Err(McpRpcError::policy_rejected("mcp_account_ref_not_allowed"));
            }
            Ok(raw.to_owned())
        }
        None => match policy.allowed_account_refs.as_slice() {
            [only] if is_clean_text(only) => Ok(only.clone()),
            [] => Err(McpRpcError::policy_rejected("mcp_account_ref_not_allowed")),
            _ => Err(McpRpcError::policy_rejected("mcp_account_ref_required")),
        },
    }
}
