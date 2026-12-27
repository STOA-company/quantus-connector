//! Guarded DigitalX order/cancel request and outcome models.
use std::fmt;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::digitalx::{
        errors::DigitalXWireError,
        types::{DigitalXOrderSnapshot, DigitalXOrderType, DigitalXStp, DigitalXTimeInForce},
    },
    core::{ConnectorError, Mode},
    order::{ApprovalRecord, IntentKey, LedgerRecord, OrderSide, PayloadFingerprint},
};

/// Explicit double-evidence operating policy for DigitalX writes (prod/live always blocked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXWritePolicy {
    pub account_id: String,
    pub mode: Mode,
    pub allow_orders: bool,
    pub dry_run: bool,
    pub revoked: bool,
    pub generation: u64,
    pub max_notional: Decimal,
    pub expires_at: UtcInstant,
}

/// Mandatory double-evidence write guard passed to every [`crate::DigitalXOrderClient`] write.
#[derive(Debug, Clone, Copy)]
pub struct DigitalXWriteGuard<'a> {
    pub policy: &'a DigitalXWritePolicy,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub request_id: &'a str,
}

/// Spot order placement request matching the reference client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: DigitalXOrderType,
    pub amount: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: Option<DigitalXTimeInForce>,
    pub best_nth: Option<u8>,
    pub stp: Option<DigitalXStp>,
    pub price_protection: Option<bool>,
    pub price_protection_percent: Option<u8>,
    pub client_order_id: Option<String>,
    pub reference_price: Option<Decimal>,
}

/// Spot cancel request (`DELETE /v2/orders` — requires matching prior order in `OrderLedgerPort`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXCancelOrderRequest {
    pub symbol: String,
    pub order_id: String,
    pub original_intent_key: IntentKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXOrderError {
    InvalidConfig {
        reason: String,
    },
    InvalidRequest {
        reason: String,
    },
    PolicyRejected {
        reason: String,
    },
    ApprovalRejected {
        reason: String,
    },
    DuplicateClientOrderId {
        client_order_id: String,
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
    Unsupported {
        reason: String,
    },
    ClockFailure,
}

impl fmt::Display for DigitalXOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "digitalx invalid config: {reason}"),
            Self::InvalidRequest { reason } => write!(f, "digitalx invalid request: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "digitalx policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "digitalx approval rejected: {reason}"),
            Self::DuplicateClientOrderId { client_order_id } => {
                write!(f, "digitalx duplicate client_order_id: {client_order_id}")
            }
            Self::Conflict { .. } => f.write_str("digitalx intent fingerprint conflict"),
            Self::GenerationMismatch { expected, actual } => {
                write!(f, "digitalx generation mismatch: {expected} != {actual}")
            }
            Self::LedgerUnavailable { reason } => {
                write!(f, "digitalx ledger unavailable: {reason}")
            }
            Self::Unsupported { reason } => write!(f, "digitalx unsupported: {reason}"),
            Self::ClockFailure => f.write_str("digitalx clock unavailable"),
        }
    }
}

impl std::error::Error for DigitalXOrderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXOrderDispatchOutcome {
    AcceptedPending {
        order_id: String,
        client_order_id: String,
        snapshot: DigitalXOrderSnapshot,
    },
    Rejected {
        wire: DigitalXWireError,
    },
    NotSent {
        wire: DigitalXWireError,
    },
    Unknown {
        reason: String,
        wire: Option<DigitalXWireError>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: Box<DigitalXOrderDispatchOutcome>,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXCancelOutcome {
    /// Follow-up `GET /v2/orders` confirmed a terminal order status.
    Resolved {
        snapshot: DigitalXOrderSnapshot,
    },
    /// `DELETE /v2/orders` acknowledged, but follow-up `GET` was still open or unavailable.
    AckPendingReconcile {
        order_id: String,
        latest: Option<DigitalXOrderSnapshot>,
        reason: String,
    },
    NotFound {
        wire: DigitalXWireError,
    },
    Rejected {
        wire: DigitalXWireError,
    },
    NotSent {
        wire: DigitalXWireError,
    },
    Unknown {
        reason: String,
        wire: Option<DigitalXWireError>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        outcome: Box<DigitalXCancelOutcome>,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

pub(crate) struct ValidatedDigitalXOrder {
    pub(crate) native_symbol: String,
    pub(crate) quote_currency: String,
    pub(crate) tif: DigitalXTimeInForce,
    pub(crate) quote_buy: bool,
    pub(crate) amount_wire: String,
    pub(crate) price_wire: Option<String>,
    pub(crate) notional: Decimal,
    pub(crate) client_order_id: String,
}

pub(crate) fn map_connector_err(err: ConnectorError) -> DigitalXOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => DigitalXOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => DigitalXOrderError::Unsupported { reason },
        ConnectorError::WriteDisabled { reason } => DigitalXOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => DigitalXOrderError::ClockFailure,
    }
}

pub(crate) fn invalid_req(reason: &str) -> DigitalXOrderError {
    DigitalXOrderError::InvalidRequest {
        reason: reason.to_owned(),
    }
}
