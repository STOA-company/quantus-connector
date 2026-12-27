//! Toss Securities order/cancel request, dispatch outcome, and write error domain types.
use std::fmt;

use rust_decimal::Decimal;

use crate::{
    order::{IntentKey, LedgerRecord, OrderSide},
    order_gate::PayloadConflict,
};

/// Toss Securities time-in-force values (`Cls` is unconditionally blocked on KR and US).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TossTimeInForce {
    Day,
    Cls,
}

impl TossTimeInForce {
    pub(crate) const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Day => "DAY",
            Self::Cls => "CLS",
        }
    }
}

/// Toss Securities order payload shape (whole-share KR/US pilot, close, or US fractional).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TossOrderKind {
    /// Whole-share limit order (KR integer won price, or US pilot decimal USD price).
    Limit { quantity: u64, price: Decimal },
    /// Whole-share market order (KR only; US whole-share market is rejected).
    Market { quantity: u64 },
    /// Close (`CLS`) order — unconditionally rejected on both KR and US.
    Close { quantity: u64, price: Decimal },
    /// US fractional USD amount market buy (`orderAmount`, scale <= 2, regular session only).
    AmountMarketBuy { order_amount: Decimal },
    /// US fractional decimal-quantity market sell (`quantity`, scale <= 6, regular session only).
    FractionalMarketSell { fractional_qty: Decimal },
}

impl TossOrderKind {
    pub(crate) const fn is_fractional(self) -> bool {
        matches!(
            self,
            Self::AmountMarketBuy { .. } | Self::FractionalMarketSell { .. }
        )
    }

    pub(crate) const fn tag_str(self) -> &'static str {
        match self {
            Self::Limit { .. } => "LIMIT",
            Self::Market { .. } => "MARKET",
            Self::Close { .. } => "CLOSE",
            Self::AmountMarketBuy { .. } => "AMOUNT_MARKET_BUY",
            Self::FractionalMarketSell { .. } => "FRACTIONAL_MARKET_SELL",
        }
    }
}

/// Single-order placement request for `POST /api/v1/orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub kind: TossOrderKind,
    pub time_in_force: Option<TossTimeInForce>,
    /// Quote-currency unit reference price required for KR `Market` and US `FractionalMarketSell`.
    /// Bound into SHA-256 `PayloadFingerprint` and `policy.max_notional`; never sent on wire JSON.
    pub market_reference_price: Option<Decimal>,
}

impl TossNewOrderRequest {
    pub fn limit(
        symbol: impl Into<String>,
        side: OrderSide,
        quantity: u64,
        price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            kind: TossOrderKind::Limit { quantity, price },
            time_in_force: Some(TossTimeInForce::Day),
            market_reference_price: None,
        }
    }

    pub fn market(symbol: impl Into<String>, side: OrderSide, quantity: u64) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            kind: TossOrderKind::Market { quantity },
            time_in_force: Some(TossTimeInForce::Day),
            market_reference_price: None,
        }
    }

    pub fn close(
        symbol: impl Into<String>,
        side: OrderSide,
        quantity: u64,
        price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            kind: TossOrderKind::Close { quantity, price },
            time_in_force: Some(TossTimeInForce::Cls),
            market_reference_price: None,
        }
    }

    pub fn amount_market_buy(symbol: impl Into<String>, order_amount: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side: OrderSide::Buy,
            kind: TossOrderKind::AmountMarketBuy { order_amount },
            time_in_force: None,
            market_reference_price: None,
        }
    }

    pub fn fractional_market_sell(symbol: impl Into<String>, fractional_qty: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side: OrderSide::Sell,
            kind: TossOrderKind::FractionalMarketSell { fractional_qty },
            time_in_force: Some(TossTimeInForce::Day),
            market_reference_price: None,
        }
    }

    pub fn with_side(mut self, side: OrderSide) -> Self {
        self.side = side;
        self
    }

    pub fn with_time_in_force(mut self, tif: TossTimeInForce) -> Self {
        self.time_in_force = Some(tif);
        self
    }

    pub fn with_market_reference_price(mut self, ref_price: Decimal) -> Self {
        self.market_reference_price = Some(ref_price);
        self
    }
}

/// Single-order cancellation request for `POST /api/v1/orders/{order_id}/cancel`.
///
/// Must match the original order in [`crate::OrderLedgerPort`] and the exact full remaining
/// quantity from `list_open_orders` before any cancel POST is transmitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub symbol: String,
    pub order_id: String,
    pub quantity: Decimal,
}

impl TossCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
        quantity: Decimal,
    ) -> Self {
        Self {
            original_intent_key,
            symbol: symbol.into(),
            order_id: order_id.into(),
            quantity,
        }
    }
}

/// Dispatch result after a single `NoRetry::send` `POST /api/v1/orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossOrderDispatchOutcome {
    Accepted {
        order_id: String,
        client_order_id: String,
    },
    /// Definite 4xx rejection containing ONLY an allowlist-sanitized error code (no raw vendor text).
    Rejected {
        status_code: u16,
        code: Option<String>,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::TossOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: TossOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result after a single `NoRetry::send` `POST /api/v1/orders/{order_id}/cancel`.
///
/// A Toss cancel ACK is NEVER final cancellation proof; it returns [`Self::CancelPendingReconcile`]
/// and records `LedgerState::Unknown` until read-only reconciliation proves final closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        ack_order_id: Option<String>,
        ack_status: String,
    },
    Rejected {
        status_code: u16,
        code: Option<String>,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::TossOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: TossCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Explicit pre-send, policy, approval, conflict, ledger, or config error from `TossOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl TossOrderError {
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
}

impl fmt::Display for TossOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid toss order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "toss order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "toss order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "toss order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "toss payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "toss order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("toss order clock unavailable"),
        }
    }
}

impl std::error::Error for TossOrderError {}
