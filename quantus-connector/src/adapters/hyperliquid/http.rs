//! Crate-private Hyperliquid HTTP transport with strict path/host allowlists, sealed exchange
//! dispatch, duplicate-key-rejecting JSON decoding, and proven pre-send vs uncertain error split.
use std::{fmt, net::IpAddr};

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry,
};
use qb_types::time::Deadline;
use serde_json::{Map, Value};

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_address, HlEnv},
        errors::{HlError, HlErrorKind},
        http_json::parse_unique_json_slice,
        testnet_approval::HlTestnetBuilderApproval,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
};

/// Only `/info` and `/exchange` are permitted on Hyperliquid REST endpoints.
pub const HL_ALLOWED_PATHS: [&str; 2] = ["/info", "/exchange"];

/// Strict allowlist of L1 action types the typed action builders and the trading client may produce.
pub(crate) const HL_ALLOWED_L1_ACTIONS: [&str; 3] = ["order", "cancel", "cancelByCloid"];

/// Money-movement / custody / bridge / multiSig action types permanently blocked on the trading client.
pub const HL_FORBIDDEN_EXCHANGE_ACTIONS: [&str; 13] = [
    "withdraw3",
    "withdraw",
    "usdSend",
    "spotSend",
    "usdClassTransfer",
    "sendAsset",
    "subAccountTransfer",
    "vaultTransfer",
    "cDeposit",
    "cWithdraw",
    "tokenDelegate",
    "convertToMultiSigUser",
    "multiSig",
];

const HL_ALLOWED_TOP_KEYS: [&str; 5] = [
    "action",
    "nonce",
    "signature",
    "vaultAddress",
    "expiresAfter",
];

/// Transport outcome separating proven pre-send aborts (zero wire transmission) from uncertain
/// network/status/decode errors that require exchange reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HlTransportError {
    PreSend { reason: String },
    Uncertain { reason: String },
}

/// Sealed, validated `/exchange` payload constructible ONLY inside the crate after passing
/// feature, policy, approval, account, catalog, signer-recovery, and strict action-allowlist checks.
pub(crate) struct AuthorizedHlExchangeDispatch {
    body: Value,
}

impl AuthorizedHlExchangeDispatch {
    pub(crate) fn new_sealed(body: Value) -> Result<Self, HlError> {
        guard_exchange_action(&body)?;
        Ok(Self { body })
    }
}

/// Crate-private HTTP transport bound to a single Hyperliquid environment (or loopback mock origin).
pub(crate) struct HlHttpClient {
    env: HlEnv,
    origin: String,
    is_override: bool,
    http: NoRetry,
}

impl fmt::Debug for HlHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlHttpClient")
            .field("env", &self.env)
            .field("origin", &self.origin)
            .field("is_override", &self.is_override)
            .finish()
    }
}

impl HlHttpClient {
    pub(crate) fn new(
        env: HlEnv,
        base_url_override: Option<&str>,
        allow_external_host: bool,
    ) -> Result<Self, ConnectorError> {
        let (origin, is_override) = match base_url_override {
            Some(raw) => {
                let normalized = normalize_origin(raw, "/info")?;
                validate_override_origin(&normalized, env, allow_external_host)?;
                (normalized, true)
            }
            None => {
                if !allow_external_host {
                    return Err(ConnectorError::invalid_config(
                        "hl_external_host_not_approved",
                    ));
                }
                (env.api_origin().to_owned(), false)
            }
        };
        let http =
            NoRetry::new().map_err(|_| ConnectorError::invalid_config("hl_http_client_init"))?;
        Ok(Self {
            env,
            origin,
            is_override,
            http,
        })
    }

    pub(crate) const fn env(&self) -> HlEnv {
        self.env
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// Sends a read-only JSON `POST /info` request with bounded response size.
    pub(crate) async fn post_info(
        &self,
        body: &Value,
        deadline: Deadline,
    ) -> Result<Value, HlError> {
        match self.post_json("/info", body, deadline).await {
            Ok(v) => Ok(v),
            Err(HlTransportError::PreSend { reason })
            | Err(HlTransportError::Uncertain { reason }) => {
                Err(HlError::new(HlErrorKind::HttpError, reason))
            }
        }
    }

    /// Sends a sealed, authorized `/exchange` payload after re-verifying the strict action allowlist,
    /// full envelope shapes, and HTTP deadline before any wire bytes are emitted.
    pub(crate) async fn post_authorized_exchange(
        &self,
        dispatch: AuthorizedHlExchangeDispatch,
        deadline: Deadline,
    ) -> Result<Value, HlTransportError> {
        if let Err(err) = guard_exchange_action(&dispatch.body) {
            return Err(HlTransportError::PreSend { reason: err.reason });
        }
        self.post_json("/exchange", &dispatch.body, deadline).await
    }

    /// Sends a signer-verified `approveBuilderFee`, only when bound to the real testnet origin.
    pub(crate) async fn post_testnet_approval(
        &self,
        approval: &HlTestnetBuilderApproval,
        deadline: Deadline,
    ) -> Result<Value, HlTransportError> {
        if self.origin != HlEnv::Testnet.api_origin() {
            let reason = "hl_approval_testnet_only".to_owned();
            return Err(HlTransportError::PreSend { reason });
        }
        self.post_json("/exchange", approval.body(), deadline).await
    }

    async fn post_json(
        &self,
        path: &str,
        body: &Value,
        deadline: Deadline,
    ) -> Result<Value, HlTransportError> {
        if let Err(err) = validate_hl_path(path) {
            return Err(HlTransportError::PreSend { reason: err.reason });
        }
        let bytes = serde_json::to_vec(body).map_err(|_| HlTransportError::PreSend {
            reason: "hl_request_serialize_failed".to_owned(),
        })?;
        if deadline.remaining().is_none_or(|rem| rem.is_zero()) {
            return Err(HlTransportError::PreSend {
                reason: "hl_http_deadline_expired_before_send".to_owned(),
            });
        }
        let url = format!("{}{path}", self.origin);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, bytes)
            .await
            .map_err(|err| HlTransportError::Uncertain {
                reason: classify_http_error(err).to_owned(),
            })?;
        let status = response.status().as_u16();
        let raw = read_body_bounded(&mut response, MAX_RESPONSE_BYTES)
            .await
            .map_err(|reason| HlTransportError::Uncertain {
                reason: format!("{reason}_http_{status}"),
            })?;
        if status == 429 {
            return Err(HlTransportError::Uncertain {
                reason: "hl_rate_limited".to_owned(),
            });
        }
        if !(200..300).contains(&status) {
            return Err(HlTransportError::Uncertain {
                reason: format!("hl_http_status_{status}"),
            });
        }
        parse_unique_json_slice(&raw).map_err(|reason| HlTransportError::Uncertain {
            reason: reason.to_owned(),
        })
    }
}

/// Ensures only `/info` and `/exchange` are reachable.
pub(crate) fn validate_hl_path(path: &str) -> Result<(), HlError> {
    if HL_ALLOWED_PATHS.contains(&path) {
        Ok(())
    } else {
        Err(HlError::new(
            HlErrorKind::ForbiddenPath,
            "hl_path_not_allowlisted",
        ))
    }
}

/// Validates the exact shape of every top-level `/exchange` envelope field (`action`, `nonce`,
/// `signature`, `vaultAddress`, `expiresAfter`) and applies [`hl_guard_l1_action`] to the action.
pub(crate) fn guard_exchange_action(body: &Value) -> Result<(), HlError> {
    let Some(root) = body.as_object() else {
        return Err(HlError::invalid_order("hl_exchange_body_not_object"));
    };
    for key in root.keys() {
        if !HL_ALLOWED_TOP_KEYS.contains(&key.as_str()) {
            return Err(HlError::new(
                HlErrorKind::ForbiddenAction,
                "hl_exchange_unexpected_top_key",
            ));
        }
    }
    validate_envelope_metadata_fields(root)?;
    let Some(action) = root.get("action") else {
        return Err(HlError::invalid_order("hl_missing_action_object"));
    };
    hl_guard_l1_action(action)
}

/// Pure custody-ban validator for a Hyperliquid L1 action object (nothing is sent).
///
/// Enforces a strict allowlist (`order`, `cancel`, `cancelByCloid`) and recursively blocks
/// forbidden custody, transfer, withdrawal, approval, and `multiSig` tokens and keys.
pub fn hl_guard_l1_action(action: &Value) -> Result<(), HlError> {
    let Some(action) = action.as_object() else {
        return Err(HlError::invalid_order("hl_missing_action_object"));
    };
    let Some(action_type) = action.get("type").and_then(Value::as_str) else {
        return Err(HlError::invalid_order("hl_missing_action_type"));
    };
    reject_if_forbidden_token(action_type)?;
    if !HL_ALLOWED_L1_ACTIONS.contains(&action_type) {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_action_type_not_allowlisted",
        ));
    }
    for (k, v) in action {
        if k == "type" {
            continue;
        }
        scan_nested_value(k, v, 1)?;
    }
    Ok(())
}

fn validate_envelope_metadata_fields(root: &Map<String, Value>) -> Result<(), HlError> {
    if root
        .get("nonce")
        .and_then(Value::as_u64)
        .is_none_or(|n| n == 0)
    {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_exchange_invalid_nonce_field",
        ));
    }
    if let Some(exp) = root.get("expiresAfter") {
        if exp.as_u64().is_none_or(|v| v == 0) {
            return Err(HlError::new(
                HlErrorKind::ForbiddenAction,
                "hl_exchange_invalid_expires_after",
            ));
        }
    }
    if let Some(vault) = root.get("vaultAddress") {
        if !vault.is_null() {
            let Some(addr) = vault.as_str() else {
                return Err(HlError::new(
                    HlErrorKind::ForbiddenAction,
                    "hl_exchange_invalid_vault_address",
                ));
            };
            drop(hl_normalize_address(addr)?);
        }
    }
    let Some(sig) = root.get("signature").and_then(Value::as_object) else {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_exchange_invalid_signature_object",
        ));
    };
    if sig.len() != 3
        || !sig.get("r").is_some_and(Value::is_string)
        || !sig.get("s").is_some_and(Value::is_string)
        || !sig
            .get("v")
            .and_then(Value::as_u64)
            .is_some_and(|v| matches!(v, 27 | 28))
    {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_exchange_malformed_signature_shape",
        ));
    }
    Ok(())
}

fn scan_nested_value(key: &str, value: &Value, depth: usize) -> Result<(), HlError> {
    if depth > 8 {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_nested_action_depth_exceeded",
        ));
    }
    let key_lower = key.to_ascii_lowercase();
    if matches!(
        key_lower.as_str(),
        "action" | "payload" | "multisig" | "multisiguser" | "outersigner" | "signatures"
    ) || key_lower.contains("withdraw")
        || key_lower.contains("transfer")
        || key_lower.contains("bridge")
    {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_forbidden_nested_key",
        ));
    }
    match value {
        Value::Object(map) => {
            for (child_k, child_v) in map {
                if child_k == "type" {
                    return Err(HlError::new(
                        HlErrorKind::ForbiddenAction,
                        "hl_forbidden_nested_action_type",
                    ));
                }
                scan_nested_value(child_k, child_v, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                scan_nested_value("item", item, depth + 1)?;
            }
        }
        Value::String(s) => {
            reject_if_forbidden_token(s)?;
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

fn reject_if_forbidden_token(raw: &str) -> Result<(), HlError> {
    let lower = raw.trim().to_ascii_lowercase();
    for forbidden in HL_FORBIDDEN_EXCHANGE_ACTIONS {
        if lower == forbidden.to_ascii_lowercase() {
            return Err(HlError::new(
                HlErrorKind::ForbiddenAction,
                format!("hl_forbidden_action_{lower}"),
            ));
        }
    }
    if matches!(
        lower.as_str(),
        "approvebuilderfee" | "approveagent" | "evmusermodify" | "batchmodify"
    ) || lower.contains("withdraw")
        || lower.contains("transfer")
        || lower.contains("bridge")
        || lower.contains("multisig")
    {
        return Err(HlError::new(
            HlErrorKind::ForbiddenAction,
            "hl_forbidden_money_movement_action",
        ));
    }
    Ok(())
}

fn validate_override_origin(
    normalized: &str,
    env: HlEnv,
    allow_external_host: bool,
) -> Result<(), ConnectorError> {
    let Some((scheme, rest)) = normalized.split_once("://") else {
        return Err(ConnectorError::invalid_config("hl_invalid_override_scheme"));
    };
    if !matches!(scheme, "https" | "http") {
        return Err(ConnectorError::invalid_config("hl_invalid_override_scheme"));
    }
    if rest.is_empty() || rest.contains('@') || rest.contains('/') || rest.contains('?') {
        return Err(ConnectorError::invalid_config(
            "hl_invalid_override_authority",
        ));
    }
    let host = extract_authority_host(rest)?;
    if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return Ok(());
    }
    if allow_external_host && scheme == "https" && normalized == env.api_origin() {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(
        "hl_override_host_not_allowed",
    ))
}

fn extract_authority_host(authority: &str) -> Result<&str, ConnectorError> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| ConnectorError::invalid_config("hl_invalid_ipv6_authority"))?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return Err(ConnectorError::invalid_config("hl_invalid_ipv6_port"));
        }
        return Ok(host);
    }
    Ok(authority.split_once(':').map_or(authority, |(h, _)| h))
}
