//! Meritz write response classification and guarded order errors.
use std::fmt;

use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use super::errors::{
    is_four_digit_business_code, meritz_sanitize_code, MERITZ_GATEWAY_REFUSALS,
    MERITZ_RATE_LIMIT_CODE, MERITZ_SERVER_ERROR_CODE, MERITZ_SUCCESS_CODES, MERITZ_TOKEN_REFUSALS,
};
use crate::{
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};

/// Category of a definite Meritz write rejection (zero raw vendor message text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeritzWriteRejectKind {
    Warning,
    TokenExpired,
    RateLimited,
    BrokerRejected,
}

impl MeritzWriteRejectKind {
    pub fn as_reason_prefix(self) -> &'static str {
        match self {
            Self::Warning => "meritz_warning",
            Self::TokenExpired => "meritz_token_expired",
            Self::RateLimited => "meritz_rate_limited",
            Self::BrokerRejected => "meritz_broker_rejected",
        }
    }
}

/// Body-first classification verdict for a Meritz write POST response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MeritzWriteVerdict {
    Accepted,
    Rejected {
        kind: MeritzWriteRejectKind,
        code: String,
    },
    Unknown {
        reason: String,
    },
}

/// Body-first judgement for a Meritz write POST response:
/// 1. Check `data.warn_cls_code` BEFORE `rsp_cd`: non-string/blank => `Unknown`; `!= "0"` => `Rejected(Warning)`.
/// 2. Non-success `rsp_cd`: token/rate/gateway/4-digit business => definite `Rejected`; `EGW00002`/other => `Unknown`.
/// 3. Acceptance requires `status == 200`, `rsp_cd == "0001"`, object `data`, and `data.warn_cls_code == "0"`.
pub(crate) fn classify_meritz_write(
    status: StatusCode,
    obj: &Map<String, Value>,
) -> MeritzWriteVerdict {
    let Some(rsp_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return MeritzWriteVerdict::Unknown {
            reason: "meritz_missing_rsp_cd".to_owned(),
        };
    };
    if let Some(data_obj) = obj.get("data").and_then(Value::as_object) {
        if let Some(warn_val) = data_obj.get("warn_cls_code") {
            match warn_val.as_str() {
                Some("0") => {}
                Some(raw) if !raw.trim().is_empty() => {
                    let code = meritz_sanitize_code(raw).unwrap_or_else(|| "unknown".to_owned());
                    return MeritzWriteVerdict::Rejected {
                        kind: MeritzWriteRejectKind::Warning,
                        code,
                    };
                }
                _ => {
                    return MeritzWriteVerdict::Unknown {
                        reason: "meritz_invalid_warn_cls_code".to_owned(),
                    };
                }
            }
        }
    }
    if MERITZ_SUCCESS_CODES.contains(&rsp_cd) {
        if status != StatusCode::OK {
            return MeritzWriteVerdict::Unknown {
                reason: format!("meritz_unexpected_http_status_{}", status.as_u16()),
            };
        }
        let Some(data_obj) = obj.get("data").and_then(Value::as_object) else {
            return MeritzWriteVerdict::Unknown {
                reason: "meritz_write_missing_data".to_owned(),
            };
        };
        if data_obj.get("warn_cls_code").and_then(Value::as_str) != Some("0") {
            return MeritzWriteVerdict::Unknown {
                reason: "meritz_write_missing_warn_cls_code".to_owned(),
            };
        }
        if rsp_cd != "0001" {
            return MeritzWriteVerdict::Unknown {
                reason: "meritz_write_non_accept_code".to_owned(),
            };
        }
        return MeritzWriteVerdict::Accepted;
    }
    classify_write_error_code(rsp_cd)
}

fn classify_write_error_code(rsp_cd: &str) -> MeritzWriteVerdict {
    let safe = meritz_sanitize_code(rsp_cd);
    if MERITZ_TOKEN_REFUSALS.contains(&rsp_cd) {
        return MeritzWriteVerdict::Rejected {
            kind: MeritzWriteRejectKind::TokenExpired,
            code: safe.unwrap_or_else(|| "EGW00123".to_owned()),
        };
    }
    if rsp_cd == MERITZ_RATE_LIMIT_CODE {
        return MeritzWriteVerdict::Rejected {
            kind: MeritzWriteRejectKind::RateLimited,
            code: MERITZ_RATE_LIMIT_CODE.to_owned(),
        };
    }
    if rsp_cd == MERITZ_SERVER_ERROR_CODE {
        return MeritzWriteVerdict::Unknown {
            reason: format!("meritz_server_error_{MERITZ_SERVER_ERROR_CODE}"),
        };
    }
    if MERITZ_GATEWAY_REFUSALS.contains(&rsp_cd) || is_four_digit_business_code(rsp_cd) {
        return MeritzWriteVerdict::Rejected {
            kind: MeritzWriteRejectKind::BrokerRejected,
            code: safe.unwrap_or_else(|| "rejected".to_owned()),
        };
    }
    MeritzWriteVerdict::Unknown {
        reason: "meritz_unclassified_write_code".to_owned(),
    }
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by `MeritzOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeritzOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl MeritzOrderError {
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

impl From<ConnectorError> for MeritzOrderError {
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

impl fmt::Display for MeritzOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid meritz order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "meritz order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "meritz order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "meritz order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "meritz payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "meritz order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("meritz order clock unavailable"),
        }
    }
}

impl std::error::Error for MeritzOrderError {}
