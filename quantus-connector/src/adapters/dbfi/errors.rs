//! DBFI `rsp_cd` & HTTP status classification and guarded order errors (zero raw message exposure).
use std::fmt;

use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::json::parse_json_reject_duplicate_keys,
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};

/// Only `rsp_cd == "00000"` represents a successful DB Securities API response.
pub const DBFI_RSP_SUCCESS: &str = "00000";

/// Classified write-endpoint HTTP + JSON + `rsp_cd` verdict (never exposes `rsp_msg`, account, or token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DbfiWriteResponseVerdict {
    Accepted(Map<String, Value>),
    Rejected { code: String },
    Unknown { reason: String },
}

/// Validates and extracts a safe ASCII-alphanumeric `rsp_cd` token (`1..=24` chars).
pub(crate) fn sanitize_rsp_cd(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 24 {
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

/// Classifies `rsp_cd` on a DBFI read response (`"00000"` only; never leaks `rsp_msg`).
pub(crate) fn classify_read_rsp_cd(obj: &Map<String, Value>) -> Result<(), String> {
    let Some(raw_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return Err("dbfi_missing_rsp_cd".to_owned());
    };
    if raw_cd == DBFI_RSP_SUCCESS {
        return Ok(());
    }
    match sanitize_rsp_cd(raw_cd) {
        Some(code) => Err(format!("dbfi_rsp_cd_{code}")),
        None => Err("dbfi_invalid_rsp_cd".to_owned()),
    }
}

/// Classifies a DBFI write POST response:
/// - HTTP 408 / 429 / 5xx / 3xx -> `Unknown`
/// - Parse failure / duplicate JSON keys / missing or unsafe `rsp_cd` -> `Unknown`
/// - HTTP 200 + `rsp_cd == "00000"` -> `Accepted(obj)`
/// - HTTP 200 or 4xx (excluding 408/429) + sanitized non-`"00000"` `rsp_cd` -> `Rejected { code }`
/// - HTTP 4xx (excluding 408/429) + `rsp_cd == "00000"` -> contradictory -> `Unknown`
pub(crate) fn classify_write_http_response(
    status: StatusCode,
    raw_body: &[u8],
) -> DbfiWriteResponseVerdict {
    if status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
        || status.is_redirection()
        || (!status.is_client_error() && status != StatusCode::OK)
    {
        return DbfiWriteResponseVerdict::Unknown {
            reason: format!("dbfi_http_status_{}", status.as_u16()),
        };
    }
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return DbfiWriteResponseVerdict::Unknown { reason },
    };
    let Some(raw_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return DbfiWriteResponseVerdict::Unknown {
            reason: "dbfi_missing_rsp_cd".to_owned(),
        };
    };
    let Some(code) = sanitize_rsp_cd(raw_cd) else {
        return DbfiWriteResponseVerdict::Unknown {
            reason: "dbfi_invalid_rsp_cd".to_owned(),
        };
    };
    if code == DBFI_RSP_SUCCESS {
        if status == StatusCode::OK {
            DbfiWriteResponseVerdict::Accepted(obj)
        } else {
            DbfiWriteResponseVerdict::Unknown {
                reason: format!("dbfi_http_status_{}_with_success_code", status.as_u16()),
            }
        }
    } else {
        DbfiWriteResponseVerdict::Rejected { code }
    }
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by `DbfiOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbfiOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl DbfiOrderError {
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

impl From<ConnectorError> for DbfiOrderError {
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

impl fmt::Display for DbfiOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid dbfi order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "dbfi order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "dbfi order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "dbfi order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "dbfi payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "dbfi order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("dbfi order clock unavailable"),
        }
    }
}

impl std::error::Error for DbfiOrderError {}
