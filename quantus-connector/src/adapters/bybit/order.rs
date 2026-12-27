//! Bybit V5 order/cancel request, dispatch outcome, and write error domain types.
use std::fmt;

use rust_decimal::Decimal;

use crate::{
    adapters::bybit::{errors::BybitErrorKind, types::BybitMarketUnit},
    order::{IntentKey, LedgerRecord, OrderSide, OrderType, TimeInForce},
    order_gate::PayloadConflict,
};

/// Single-order placement request for `POST /v5/order/create` (Spot or USDT Linear UTA).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub qty: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: Option<TimeInForce>,
    pub market_unit: Option<BybitMarketUnit>,
    pub reduce_only: bool,
    pub tp_px: Option<Decimal>,
    pub sl_px: Option<Decimal>,
    pub order_link_id: Option<String>,
    /// Quote-currency unit reference price required for Spot `baseCoin` market and Linear market
    /// orders. Used strictly for `policy.max_notional` checks and SHA-256 fingerprinting;
    /// never serialized onto Bybit wire JSON.
    pub market_reference_price: Option<Decimal>,
}

impl BybitNewOrderRequest {
    pub fn limit(symbol: impl Into<String>, side: OrderSide, qty: Decimal, price: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Limit,
            qty,
            price: Some(price),
            time_in_force: Some(TimeInForce::Gtc),
            market_unit: None,
            reduce_only: false,
            tp_px: None,
            sl_px: None,
            order_link_id: None,
            market_reference_price: None,
        }
    }

    pub fn market(symbol: impl Into<String>, side: OrderSide, qty: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Market,
            qty,
            price: None,
            time_in_force: None,
            market_unit: None,
            reduce_only: false,
            tp_px: None,
            sl_px: None,
            order_link_id: None,
            market_reference_price: None,
        }
    }

    pub fn with_time_in_force(mut self, tif: TimeInForce) -> Self {
        self.time_in_force = Some(tif);
        self
    }

    pub fn with_market_unit(mut self, unit: BybitMarketUnit) -> Self {
        self.market_unit = Some(unit);
        self
    }

    pub fn with_reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    pub fn with_tp_px(mut self, tp_px: Decimal) -> Self {
        self.tp_px = Some(tp_px);
        self
    }

    pub fn with_sl_px(mut self, sl_px: Decimal) -> Self {
        self.sl_px = Some(sl_px);
        self
    }

    pub fn with_order_link_id(mut self, order_link_id: impl Into<String>) -> Self {
        self.order_link_id = Some(order_link_id.into());
        self
    }

    pub fn with_market_reference_price(mut self, ref_price: Decimal) -> Self {
        self.market_reference_price = Some(ref_price);
        self
    }
}

/// Single-order cancellation request for `POST /v5/order/cancel`, pre-bound to the original
/// order record stored in [`crate::OrderLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub symbol: String,
    pub order_id: String,
    pub order_link_id: Option<String>,
}

impl BybitCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
    ) -> Self {
        Self {
            original_intent_key,
            symbol: symbol.into(),
            order_id: order_id.into(),
            order_link_id: None,
        }
    }

    pub fn with_order_link_id(mut self, order_link_id: impl Into<String>) -> Self {
        self.order_link_id = Some(order_link_id.into());
        self
    }
}

/// Dispatch result after a single `NoRetry::send` `POST /v5/order/create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BybitOrderDispatchOutcome {
    Accepted {
        order_id: String,
        order_link_id: String,
    },
    Rejected {
        ret_code: i64,
        ret_msg: String,
        error_kind: BybitErrorKind,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BybitOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BybitOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BybitOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result after a single `NoRetry::send` `POST /v5/order/cancel`.
///
/// An exchange cancel ACK is NEVER final cancellation proof; it returns
/// [`Self::CancelPendingReconcile`] and records `Unknown` in the ledger until read reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BybitCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        order_link_id: Option<String>,
    },
    Rejected {
        ret_code: i64,
        ret_msg: String,
        error_kind: BybitErrorKind,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::BybitOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BybitCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BybitCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Explicit pre-send, policy, approval, conflict, ledger, or config error from `BybitOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BybitOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl BybitOrderError {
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

impl fmt::Display for BybitOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid bybit order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "bybit order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "bybit order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "bybit order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "bybit payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "bybit order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("bybit order clock unavailable"),
        }
    }
}

impl std::error::Error for BybitOrderError {}
