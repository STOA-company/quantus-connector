//! Binance order, cancel, and conditional protective exit dispatch outcomes and error types.
use std::fmt;

use crate::{
    adapters::binance::errors::BinanceErrorKind, order::LedgerRecord, order_gate::PayloadConflict,
};

/// Dispatch result after a single `NoRetry` Binance order POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceOrderDispatchOutcome {
    Accepted {
        order_id: String,
        client_order_id: String,
    },
    Rejected {
        code: i64,
        error_kind: BinanceErrorKind,
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BinanceOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BinanceOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result after a single `NoRetry` Binance order cancel DELETE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        client_order_id: Option<String>,
    },
    Rejected {
        code: i64,
        error_kind: BinanceErrorKind,
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BinanceOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BinanceCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result after a single `NoRetry` `POST /fapi/v1/algoOrder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceAlgoDispatchOutcome {
    Accepted {
        algo_id: String,
        client_algo_id: String,
        parent_client_order_id: String,
        algo_status: String,
    },
    Rejected {
        code: i64,
        error_kind: BinanceErrorKind,
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BinanceOrderClient::submit_attached_exit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceAlgoSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_algo_id: String,
        outcome: BinanceAlgoDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result after a single `NoRetry` `DELETE /fapi/v1/algoOrder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceCancelAlgoOutcome {
    CancelPendingReconcile {
        algo_id: String,
        client_algo_id: Option<String>,
    },
    Rejected {
        code: i64,
        error_kind: BinanceErrorKind,
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BinanceOrderClient::cancel_algo_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceCancelAlgoSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BinanceCancelAlgoOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Explicit pre-send, policy, approval, conflict, ledger, or config error from `BinanceOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinanceOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl BinanceOrderError {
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
}

impl fmt::Display for BinanceOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid binance order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "binance order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "binance order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "binance order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "binance payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "binance order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("binance order clock unavailable"),
        }
    }
}

impl std::error::Error for BinanceOrderError {}
