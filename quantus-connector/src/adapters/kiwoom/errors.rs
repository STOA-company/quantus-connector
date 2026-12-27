//! Kiwoom `return_code` classification and guarded order error types (zero raw vendor message exposure).
use std::fmt;

use serde_json::{Map, Value};

use crate::{
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};

/// Kiwoom unexpected backend error code (`예기치 못한 에러`): always `Unknown` on writes, never retryable.
pub const KIWOOM_UNEXPECTED_ERROR_CODE: i64 = 1999;

/// Normalized classification of a Kiwoom write response's `return_code` (never exposes `return_msg`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KiwoomWriteReturnVerdict {
    Accepted,
    Rejected { return_code: i64 },
    Unknown { reason: String },
}

/// Classifies `return_code` on a Kiwoom read response (`return_code == 0` required; never leaks `return_msg`).
pub(crate) fn classify_read_return_code(obj: &Map<String, Value>) -> Result<(), String> {
    let Some(raw) = obj.get("return_code") else {
        return Err("kiwoom_missing_return_code".to_owned());
    };
    let Some(code) = raw.as_i64() else {
        return Err("kiwoom_non_integer_return_code".to_owned());
    };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("kiwoom_rejected_return_code_{code}"))
    }
}

/// Classifies `return_code` on a Kiwoom write response:
/// - `0` => `Accepted`
/// - missing / non-integer / `1999` => `Unknown` (never resubmit!)
/// - any other integer => definite `Rejected { return_code }` (never exposes `return_msg`)
pub(crate) fn classify_write_return_code(obj: &Map<String, Value>) -> KiwoomWriteReturnVerdict {
    let Some(raw) = obj.get("return_code") else {
        return KiwoomWriteReturnVerdict::Unknown {
            reason: "kiwoom_missing_return_code".to_owned(),
        };
    };
    let Some(code) = raw.as_i64() else {
        return KiwoomWriteReturnVerdict::Unknown {
            reason: "kiwoom_non_integer_return_code".to_owned(),
        };
    };
    if code == 0 {
        KiwoomWriteReturnVerdict::Accepted
    } else if code == KIWOOM_UNEXPECTED_ERROR_CODE {
        KiwoomWriteReturnVerdict::Unknown {
            reason: "kiwoom_unexpected_error_1999".to_owned(),
        }
    } else {
        KiwoomWriteReturnVerdict::Rejected { return_code: code }
    }
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by `KiwoomOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiwoomOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl KiwoomOrderError {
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

impl From<ConnectorError> for KiwoomOrderError {
    fn from(error: ConnectorError) -> Self {
        match error {
            ConnectorError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            ConnectorError::Unsupported { reason } => Self::PreSendRejected { reason },
            ConnectorError::WriteDisabled { reason } => Self::PreSendRejected { reason },
            ConnectorError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl fmt::Display for KiwoomOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid kiwoom order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "kiwoom order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => {
                write!(f, "kiwoom order policy rejected: {reason}")
            }
            Self::ApprovalRejected { reason } => {
                write!(f, "kiwoom order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "kiwoom payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "kiwoom order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("kiwoom order clock unavailable"),
        }
    }
}

impl std::error::Error for KiwoomOrderError {}
