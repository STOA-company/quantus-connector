//! NH read-only `rsp_cd` allowlist constants and envelope classification (zero raw vendor message exposure).
use crate::{
    adapters::nh::json::{NhJson, NhJsonObject},
    core::ConnectorError,
    order_gate::{OrderGateError, PayloadConflict},
};
use std::fmt;

/// Accepted response codes for NH reads.
pub const NH_SUCCESS_CODES: &[&str] = &["00000", "00166", "00221", "13578"];

/// Documented NH API pagination continuation response codes.
pub const NH_CONTINUATION_CODES: &[&str] = &["00165", "00218"];

/// NH invalid access token business code (fail-closed, zero automatic token re-issuance).
pub const NH_INVALID_TOKEN_CODE: &str = "IGW40043";

const READ_ERROR_WORDS: &[&str] = &["완료되지", "미완료", "불완료", "실패", "오류", "에러"];

pub(crate) fn sanitize_rsp_cd(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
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

pub(crate) fn extract_envelope_messages(
    obj: &NhJsonObject,
) -> Result<(Option<&str>, Option<&str>), String> {
    let nested = match obj.get("message") {
        None | Some(NhJson::Null) => None,
        Some(NhJson::Object(map)) => Some(map),
        Some(_) => return Err("nh_malformed_message_block".to_owned()),
    };
    let top_msg = match obj.get("rsp_msg") {
        None | Some(NhJson::Null) => None,
        Some(NhJson::String(s)) if s.chars().any(char::is_control) => {
            return Err("nh_control_char_in_message".to_owned());
        }
        Some(NhJson::String(s)) => (!s.trim().is_empty()).then_some(s.as_str()),
        Some(_) => return Err("nh_malformed_rsp_msg".to_owned()),
    };
    let usr_msg = match nested.and_then(|m| m.get("usr_msg")) {
        None | Some(NhJson::Null) => None,
        Some(NhJson::String(s)) if s.chars().any(char::is_control) => {
            return Err("nh_control_char_in_message".to_owned());
        }
        Some(NhJson::String(s)) => (!s.trim().is_empty()).then_some(s.as_str()),
        Some(_) => return Err("nh_malformed_usr_msg".to_owned()),
    };
    Ok((top_msg, usr_msg))
}

/// Classifies an NH read response envelope, returning the trimmed `rsp_cd` on success/continuation.
pub(crate) fn classify_read_envelope(obj: &NhJsonObject) -> Result<String, String> {
    let Some(raw_cd) = obj.get("rsp_cd").and_then(NhJson::as_str) else {
        return Err("nh_missing_rsp_cd".to_owned());
    };
    if raw_cd.chars().any(char::is_control) {
        return Err("nh_invalid_rsp_cd".to_owned());
    }
    let code = raw_cd.trim();
    if code == NH_INVALID_TOKEN_CODE {
        return Err("nh_token_rejected".to_owned());
    }
    let (top_msg, usr_msg) = extract_envelope_messages(obj)?;
    let ok_code = NH_SUCCESS_CODES.contains(&code) || NH_CONTINUATION_CODES.contains(&code);
    if !ok_code {
        return match sanitize_rsp_cd(code) {
            Some(_) => Err("nh_read_rsp_cd_unknown".to_owned()),
            None => Err("nh_invalid_rsp_cd".to_owned()),
        };
    }
    for text in [top_msg, usr_msg].into_iter().flatten() {
        if READ_ERROR_WORDS.iter().any(|word| text.contains(word)) {
            return Err("nh_read_error_message".to_owned());
        }
    }
    Ok(code.to_owned())
}

/// Request/auth rejection codes from https://www.nhplug.com/testbed-howto
/// Rate limits are classified separately in errors_classify.rs.
pub const NH_DEFINITE_REJECT_CODES: &[&str] = &[
    "IGW40012", "IGW40018", "IGW40050", "IGW40051", "IGW40301", "IGW40302", "IGW40401",
];

/// Classified NH write-endpoint HTTP + JSON + `rsp_cd` + `Output_0` verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NhWriteResponseVerdict {
    Accepted {
        order_no_raw: String,
        order_no_u64: u64,
    },
    Rejected {
        code: String,
    },
    Unknown {
        reason: String,
    },
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by `NhOrderClient`.
#[derive(Clone, PartialEq, Eq)]
pub enum NhOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

// Neither untrusted ledger details nor payload conflict keys belong in diagnostics.
impl fmt::Debug for NhOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidConfig { .. } => "NhOrderError::InvalidConfig",
            Self::PreSendRejected { .. } => "NhOrderError::PreSendRejected",
            Self::PolicyRejected { .. } => "NhOrderError::PolicyRejected",
            Self::ApprovalRejected { .. } => "NhOrderError::ApprovalRejected",
            Self::Conflict(_) => "NhOrderError::Conflict",
            Self::LedgerUnavailable { .. } => "NhOrderError::LedgerUnavailable",
            Self::ClockFailure => "NhOrderError::ClockFailure",
        })
    }
}

impl NhOrderError {
    pub(crate) fn invalid_config(r: impl Into<String>) -> Self {
        Self::InvalidConfig { reason: r.into() }
    }
    pub(crate) fn pre_send_rejected(r: impl Into<String>) -> Self {
        Self::PreSendRejected { reason: r.into() }
    }
    pub(crate) fn policy_rejected(r: impl Into<String>) -> Self {
        Self::PolicyRejected { reason: r.into() }
    }
    pub(crate) fn approval_rejected(r: impl Into<String>) -> Self {
        Self::ApprovalRejected { reason: r.into() }
    }
    pub(crate) fn ledger_unavailable(r: impl Into<String>) -> Self {
        Self::LedgerUnavailable { reason: r.into() }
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

impl From<ConnectorError> for NhOrderError {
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

impl fmt::Display for NhOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid nh order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "nh order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "nh order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "nh order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "nh payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "nh order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("nh order clock unavailable"),
        }
    }
}

impl std::error::Error for NhOrderError {}
