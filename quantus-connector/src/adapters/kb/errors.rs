//! KB Securities write error types, contract codes, and B2C REST envelope classification.
use std::fmt;

use serde_json::{Map, Value};

use crate::{
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};

/// Contract error code when KR cancel preflight (`SSQM2341`) is `Observed::Unknown` or unverified.
pub const KB_KR_PARTIAL_CANCEL_UNVERIFIED: &str = "kb_kr_partial_cancel_unverified";

/// Contract error code when KR cancel detects partial or full fills (`tl_ccls_q > 0`).
pub const KB_KR_PARTIAL_CANCEL_FORBIDDEN: &str = "kb_kr_partial_cancel_forbidden";

/// Contract error code when US `skam2101` / `skqm2106` is attempted without Global One Market enrollment.
pub const KB_US_INTEGRATED_MARGIN_UNSUPPORTED: &str = "integrated_margin_unsupported";

/// Contract error code when a post-dispatch `record_outcome` and its `Unknown` fallback both fail,
/// freezing further writes for that account inside `KbOrderClient` with 0 claims and 0 HTTP.
pub const KB_ACCOUNT_FROZEN_AFTER_OUTCOME_PERSIST_FAILURE: &str =
    "kb_account_frozen_after_outcome_persist_failure";

/// Explicit pre-send, policy, approval, conflict, ledger, or config error from `KbOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KbOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl KbOrderError {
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

    pub(crate) fn from_gate_error(err: OrderGateError) -> Self {
        match err {
            OrderGateError::InvalidConfig { reason } => Self::invalid_config(reason),
            OrderGateError::InvalidRequest { reason } => Self::pre_send_rejected(reason),
            OrderGateError::PolicyRejected { reason } => Self::policy_rejected(reason),
            OrderGateError::ApprovalRejected { reason } => Self::approval_rejected(reason),
            OrderGateError::Conflict(conflict) => Self::Conflict(conflict),
            OrderGateError::LedgerUnavailable { reason } => Self::ledger_unavailable(reason),
            OrderGateError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl From<ConnectorError> for KbOrderError {
    fn from(err: ConnectorError) -> Self {
        match err {
            ConnectorError::Unsupported { reason } | ConnectorError::WriteDisabled { reason } => {
                Self::pre_send_rejected(reason)
            }
            ConnectorError::InvalidConfig { reason } => Self::invalid_config(reason),
            ConnectorError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl fmt::Display for KbOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid kb order config: {reason}"),
            Self::PreSendRejected { reason } => write!(f, "kb order rejected pre-send: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "kb order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "kb order approval rejected: {reason}"),
            Self::Conflict(conflict) => write!(
                f,
                "kb payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "kb order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("kb order clock unavailable"),
        }
    }
}

impl std::error::Error for KbOrderError {}

/// Result of classifying a KB B2C REST HTTP-200 JSON envelope (`dataHeader` + `dataBody`).
pub(crate) enum KbEnvelope<'a> {
    /// `resultCode == "200"` and `processFlag == "A"` with object `dataBody`.
    Completed(&'a Map<String, Value>),
    /// Any `resultCode != "200"`, `processFlag != "A"` (including `"B"`), or malformed envelope.
    Unknown { reason: String },
}

/// Classifies a parsed KB JSON response.
/// - Only `resultCode == "200"` and `processFlag == "A"` with an object `dataBody` is completed.
/// - Every `processFlag != "A"` (including `"B"` such as `ssam1801` `B/1853`) and any malformed
///   envelope stays `Unknown` (fail-closed; never auto-confirmed as `Rejected`, never echoed raw text).
pub(crate) fn classify_kb_envelope<'a>(value: &'a Value) -> KbEnvelope<'a> {
    let Some(root) = value.as_object() else {
        return KbEnvelope::Unknown {
            reason: "kb_response_not_object".to_owned(),
        };
    };
    let Some(header) = root.get("dataHeader").and_then(Value::as_object) else {
        return KbEnvelope::Unknown {
            reason: "kb_missing_data_header".to_owned(),
        };
    };
    let result_code = header.get("resultCode").and_then(Value::as_str);
    let process_flag = header.get("processFlag").and_then(Value::as_str);
    if result_code == Some("200") && process_flag == Some("A") {
        let Some(body) = root.get("dataBody").and_then(Value::as_object) else {
            return KbEnvelope::Unknown {
                reason: "kb_missing_data_body".to_owned(),
            };
        };
        return KbEnvelope::Completed(body);
    }
    if result_code == Some("200") && process_flag == Some("B") {
        return KbEnvelope::Unknown {
            reason: "kb_process_flag_b_unverified".to_owned(),
        };
    }
    KbEnvelope::Unknown {
        reason: "kb_envelope_not_completed".to_owned(),
    }
}
