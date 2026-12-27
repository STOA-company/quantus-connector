//! Guarded Saxo OpenAPI order/amend/cancel request, policy, and outcome models.
use std::fmt;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::saxo::{
        reject_codes::SaxoWriteFailure,
        types::{SaxoDurationType, SaxoMarket, SaxoOrderSnapshot, SaxoOrderType},
    },
    core::{ConnectorError, Mode},
    order::{ApprovalRecord, IntentKey, LedgerRecord, OrderSide, PayloadFingerprint},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoWritePolicy {
    pub account_id: String,
    pub mode: Mode,
    pub allow_orders: bool,
    pub dry_run: bool,
    pub revoked: bool,
    pub generation: u64,
    pub max_notional: Decimal,
    pub expires_at: UtcInstant,
}

#[derive(Debug, Clone, Copy)]
pub struct SaxoWriteGuard<'a> {
    pub policy: &'a SaxoWritePolicy,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub request_id: &'a str,
}

/// Quantity-only Saxo order placement request (`US`, `SG`, `FX`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoNewOrderRequest {
    pub symbol: String,
    pub market: SaxoMarket,
    pub side: OrderSide,
    pub order_type: SaxoOrderType,
    pub quantity: u64,
    pub price: Option<Decimal>,
    pub stop_price: Option<Decimal>,
    pub duration: SaxoDurationType,
    pub expire_at: Option<UtcInstant>,
    pub client_key: Option<String>,
    pub reference_price: Option<Decimal>,
}

/// Amend request (`PATCH /trade/v2/orders`): `new_remaining_qty` is added to `FilledAmount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoAmendOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub market: SaxoMarket,
    pub side: OrderSide,
    pub order_type: SaxoOrderType,
    pub new_remaining_qty: u64,
    pub price: Option<Decimal>,
    pub stop_price: Option<Decimal>,
    pub duration: Option<SaxoDurationType>,
    pub expire_at: Option<UtcInstant>,
    pub reference_price: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoCancelOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub market: SaxoMarket,
    pub original_intent_key: IntentKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoOrderError {
    InvalidConfig {
        reason: String,
    },
    InvalidRequest {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
    PolicyRejected {
        reason: String,
    },
    ApprovalRejected {
        reason: String,
    },
    Conflict {
        existing: PayloadFingerprint,
        requested: PayloadFingerprint,
    },
    GenerationMismatch {
        expected: u64,
        actual: u64,
    },
    LedgerUnavailable {
        reason: String,
    },
    ClockFailure,
}

impl fmt::Display for SaxoOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "saxo invalid config: {reason}"),
            Self::InvalidRequest { reason } => write!(f, "saxo invalid request: {reason}"),
            Self::Unsupported { reason } => write!(f, "saxo unsupported: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "saxo policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "saxo approval rejected: {reason}"),
            Self::Conflict { .. } => f.write_str("saxo intent fingerprint conflict"),
            Self::GenerationMismatch { expected, actual } => {
                write!(f, "saxo generation mismatch: {expected} != {actual}")
            }
            Self::LedgerUnavailable { reason } => write!(f, "saxo ledger unavailable: {reason}"),
            Self::ClockFailure => f.write_str("saxo clock unavailable"),
        }
    }
}

impl std::error::Error for SaxoOrderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoOrderDispatchOutcome {
    Accepted {
        snapshot: SaxoOrderSnapshot,
    },
    Rejected {
        failure: SaxoWriteFailure,
    },
    Unknown {
        observed_order_id: Option<String>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        external_reference: String,
        outcome: Box<SaxoOrderDispatchOutcome>,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoCancelOutcome {
    /// Confirmed terminal state from `Status=All` row or unique confirmed last activity.
    Resolved {
        snapshot: SaxoOrderSnapshot,
    },
    /// DELETE acknowledged, still pending or absent without confirmed final activity + `FilledAmount`.
    UnknownPendingReconcile {
        order_id: String,
        latest: Option<SaxoOrderSnapshot>,
        reason: String,
    },
    Rejected {
        failure: SaxoWriteFailure,
    },
    Unknown {
        observed_order_id: Option<String>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        outcome: Box<SaxoCancelOutcome>,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

pub(crate) fn map_saxo_conn_err(err: ConnectorError) -> SaxoOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => SaxoOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => SaxoOrderError::Unsupported { reason },
        ConnectorError::WriteDisabled { reason } => SaxoOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => SaxoOrderError::ClockFailure,
    }
}

pub(crate) fn bad_req(reason: &str) -> SaxoOrderError {
    SaxoOrderError::InvalidRequest {
        reason: reason.to_owned(),
    }
}
