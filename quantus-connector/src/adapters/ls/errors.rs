//! LS Securities `rsp_cd` & HTTP status classification and guarded order error definitions.
use std::fmt;

use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::{
    adapters::ls::json::parse_json_reject_duplicate_keys,
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};

/// Classified write-endpoint HTTP + JSON + `rsp_cd` verdict (never exposes `rsp_msg` or secrets).
///
/// Per LS TR guide (`20261007070834325`) and ``, LS publishes no definite non-acceptance
/// `rsp_cd` allowlist for order writes: any non-zero `rsp_cd` remains `Unknown` pending reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LsWriteResponseVerdict {
    Accepted(Map<String, Value>),
    Unknown { reason: String },
}

/// Returns `true` iff `raw` is a non-empty ASCII string of `'0'` digits (`"00000"`, `"0000"`, `"0"`).
pub(crate) fn is_all_zero_rsp_cd(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b == b'0')
}

/// Validates and extracts a safe ASCII-alphanumeric `rsp_cd` token (`1..=40` chars).
pub(crate) fn sanitize_rsp_cd(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 40 {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Returns `true` when `rsp_cd` is an official LS read success code for `tr_cd`:
/// - All-zero `rsp_cd` for any read TR
/// - `"00136"` for `COSAQ00102` and `CSPAQ12200` (published response example)
/// - `"00001"` for `COSOQ00201`
pub(crate) fn is_ls_read_success(tr_cd: &str, rsp_cd: &str) -> bool {
    if is_all_zero_rsp_cd(rsp_cd) {
        return true;
    }
    matches!(
        (tr_cd, rsp_cd),
        ("COSAQ00102" | "CSPAQ12200", "00136") | ("COSOQ00201", "00001")
    )
}

/// Classifies `rsp_cd` on an LS read response (never leaks `rsp_msg`).
pub(crate) fn classify_read_rsp_cd(tr_cd: &str, obj: &Map<String, Value>) -> Result<(), String> {
    let Some(raw_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return Err("ls_missing_rsp_cd".to_owned());
    };
    if raw_cd.trim().is_empty() {
        return Err("ls_missing_rsp_cd".to_owned());
    }
    if is_ls_read_success(tr_cd, raw_cd) {
        return Ok(());
    }
    match sanitize_rsp_cd(raw_cd) {
        Some(code) => Err(format!("ls_rsp_cd_{code}")),
        None => Err("ls_invalid_rsp_cd".to_owned()),
    }
}

/// Classifies an LS write POST response:
/// - Only HTTP 200 + valid duplicate-free JSON object + all-zero `rsp_cd` -> `Accepted(obj)`.
/// - Any non-200 HTTP status (401/429/408/5xx/3xx/4xx), parse error, missing/non-zero `rsp_cd`
///   -> `Unknown` (never clears claim, never retries, never leaks `rsp_msg`).
pub(crate) fn classify_write_http_response(
    status: StatusCode,
    raw_body: &[u8],
) -> LsWriteResponseVerdict {
    if status != StatusCode::OK {
        return LsWriteResponseVerdict::Unknown {
            reason: format!("ls_http_status_{}", status.as_u16()),
        };
    }
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return LsWriteResponseVerdict::Unknown { reason },
    };
    let Some(raw_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return LsWriteResponseVerdict::Unknown {
            reason: "ls_missing_rsp_cd".to_owned(),
        };
    };
    if is_all_zero_rsp_cd(raw_cd) {
        return LsWriteResponseVerdict::Accepted(obj);
    }
    match sanitize_rsp_cd(raw_cd) {
        Some(code) => LsWriteResponseVerdict::Unknown {
            reason: format!("ls_write_unverified_rsp_cd_{code}"),
        },
        None => LsWriteResponseVerdict::Unknown {
            reason: "ls_invalid_rsp_cd".to_owned(),
        },
    }
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by `LsOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl LsOrderError {
    pub(crate) fn invalid_config(reason: impl Into<String>) -> Self {
        Self::InvalidConfig {
            reason: reason.into(),
        }
    }

    pub(crate) fn pre_send_rejected(reason: impl Into<String>) -> Self {
        Self::PreSendRejected {
            reason: reason.into(),
        }
    }

    pub(crate) fn policy_rejected(reason: impl Into<String>) -> Self {
        Self::PolicyRejected {
            reason: reason.into(),
        }
    }

    pub(crate) fn approval_rejected(reason: impl Into<String>) -> Self {
        Self::ApprovalRejected {
            reason: reason.into(),
        }
    }

    pub(crate) fn ledger_unavailable(reason: impl Into<String>) -> Self {
        Self::LedgerUnavailable {
            reason: reason.into(),
        }
    }

    pub(crate) fn from_gate_error(error: OrderGateError) -> Self {
        match error {
            OrderGateError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            OrderGateError::InvalidRequest { reason } => Self::PreSendRejected { reason },
            OrderGateError::PolicyRejected { reason } => Self::PolicyRejected { reason },
            OrderGateError::ApprovalRejected { reason } => Self::ApprovalRejected { reason },
            OrderGateError::Conflict(conflict) => Self::Conflict(conflict),
            OrderGateError::LedgerUnavailable { reason } => Self::LedgerUnavailable { reason },
            OrderGateError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl From<ConnectorError> for LsOrderError {
    fn from(error: ConnectorError) -> Self {
        match error {
            ConnectorError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            ConnectorError::Unsupported { reason } | ConnectorError::WriteDisabled { reason } => {
                Self::PreSendRejected { reason }
            }
            ConnectorError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl fmt::Display for LsOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid ls order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "ls order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "ls order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "ls order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "ls payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "ls order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("ls order clock unavailable"),
        }
    }
}

impl std::error::Error for LsOrderError {}
