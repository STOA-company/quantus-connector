//! Order request, response, lookup, snapshot, fill, and error types for KRW spot adapters.
use std::fmt;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        errors::{KrwErrorKind, KrwWireError},
        tick::KrwTickLadder,
    },
    order::{IntentKey, LedgerRecord, OrderSide, OrderType},
    order_gate::PayloadConflict,
};

/// This connector accepts only limit orders on KRW quote markets.
pub const KRW_COIN_LIMIT_ONLY_REASON: &str = "krw_coin_limit_only";

/// Supported canonical candle timeframes across Upbit, Bithumb, and Korbit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KrwTimeframe {
    M1,
    M5,
    M15,
    H1,
    H4,
    D1,
}

impl KrwTimeframe {
    /// Upbit / Bithumb `/v1/candles/{suffix}` path segment.
    pub const fn v1_candle_suffix(self) -> &'static str {
        match self {
            Self::M1 => "minutes/1",
            Self::M5 => "minutes/5",
            Self::M15 => "minutes/15",
            Self::H1 => "minutes/60",
            Self::H4 => "minutes/240",
            Self::D1 => "days",
        }
    }

    /// Korbit `/v2/candles` `interval` query parameter.
    pub const fn korbit_interval(self) -> &'static str {
        match self {
            Self::M1 => "1",
            Self::M5 => "5",
            Self::M15 => "15",
            Self::H1 => "60",
            Self::H4 => "240",
            Self::D1 => "1D",
        }
    }

    /// Bar duration in milliseconds.
    pub const fn duration_ms(self) -> i64 {
        match self {
            Self::M1 => 60_000,
            Self::M5 => 300_000,
            Self::M15 => 900_000,
            Self::H1 => 3_600_000,
            Self::H4 => 14_400_000,
            Self::D1 => 86_400_000,
        }
    }
}

/// Window and page cap for KRW OHLCV candle queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KrwCandleWindow {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub limit: usize,
}

/// New spot order request submitted through a guarded KRW order client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub price: Option<Decimal>,
    pub client_order_id: Option<String>,
    /// Required for Korbit KRW markets (dynamic `tickSizePolicy`); optional override on Upbit/Bithumb
    /// (which default to their official documented KRW tick ladders).
    pub tick_ladder: Option<KrwTickLadder>,
    /// Optional explicit minimum notional override (defaults to `5000` KRW on Upbit/Bithumb/Korbit).
    pub min_notional: Option<Decimal>,
}

impl KrwNewOrderRequest {
    pub fn limit(
        symbol: impl Into<String>,
        side: OrderSide,
        quantity: Decimal,
        price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Limit,
            quantity,
            price: Some(price),
            client_order_id: None,
            tick_ladder: None,
            min_notional: None,
        }
    }

    pub fn market(symbol: impl Into<String>, side: OrderSide, quantity: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Market,
            quantity,
            price: None,
            client_order_id: None,
            tick_ladder: None,
            min_notional: None,
        }
    }

    pub fn with_client_order_id(mut self, id: impl Into<String>) -> Self {
        self.client_order_id = Some(id.into());
        self
    }

    pub fn with_tick_ladder(mut self, ladder: KrwTickLadder) -> Self {
        self.tick_ladder = Some(ladder);
        self
    }

    pub fn with_min_notional(mut self, min_notional: Decimal) -> Self {
        self.min_notional = Some(min_notional);
        self
    }
}

/// Single-order cancellation request pre-bound to the original [`IntentKey`] in [`crate::OrderLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
}

impl KrwCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
    ) -> Self {
        Self {
            original_intent_key,
            symbol: symbol.into(),
            order_id: order_id.into(),
            client_order_id: None,
        }
    }

    pub fn with_client_order_id(mut self, id: impl Into<String>) -> Self {
        self.client_order_id = Some(id.into());
        self
    }
}

/// Individual order lookup key — strictly enforces exactly ONE of `order_id` or `client_order_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwOrderLookup {
    pub symbol: String,
    pub order_id: Option<String>,
    pub client_order_id: Option<String>,
}

impl KrwOrderLookup {
    pub fn by_order_id(symbol: impl Into<String>, order_id: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: Some(order_id.into()),
            client_order_id: None,
        }
    }

    pub fn by_client_order_id(
        symbol: impl Into<String>,
        client_order_id: impl Into<String>,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            client_order_id: Some(client_order_id.into()),
        }
    }

    pub fn raw(
        symbol: impl Into<String>,
        order_id: Option<String>,
        client_order_id: Option<String>,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            order_id,
            client_order_id,
        }
    }
}

/// Single fill item attached to a KRW order detail or trade-history endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwMyTrade {
    pub id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: Option<OrderSide>,
    pub price: Decimal,
    pub amount: Decimal,
    pub funds: Option<Decimal>,
    pub fee: Decimal,
    pub fee_asset: String,
    pub timestamp_ms: i64,
}

/// Parsed venue order snapshot (`side`/`order_type` remain `None` on sparse cancel responses — never guessed!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwOrderSnapshot {
    pub id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: Option<OrderSide>,
    pub order_type: Option<OrderType>,
    pub amount: Option<Decimal>,
    pub amount_quote: Option<Decimal>,
    pub price: Option<Decimal>,
    pub filled: Decimal,
    pub remaining: Option<Decimal>,
    pub cost: Option<Decimal>,
    pub status: String,
    pub timestamp_ms: i64,
    pub trades: Vec<KrwMyTrade>,
    pub observed_at: UtcInstant,
}

/// Target order bound to a persisted ledger intent for read-only reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwReconcileTarget {
    pub intent_key: IntentKey,
    pub symbol: String,
    pub client_order_id: String,
    pub order_id: Option<String>,
}

/// Result of a single `NoRetry` create-order HTTP call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwOrderDispatchOutcome {
    Accepted {
        order_id: String,
        client_order_id: String,
    },
    Rejected {
        error_code: String,
        message: String,
        error_kind: KrwErrorKind,
    },
    Unknown {
        reason: String,
        wire_error: Option<KrwWireError>,
    },
}

/// Result returned by `submit_order` on a KRW order client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KrwOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Result of a single `NoRetry` cancel-order HTTP call.
///
/// An exchange cancel ACK is NEVER final cancellation proof; it returns
/// [`Self::CancelPendingReconcile`] and records `Unknown` until read reconciliation confirms zero remaining.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        client_order_id: Option<String>,
    },
    Rejected {
        error_code: String,
        message: String,
        error_kind: KrwErrorKind,
    },
    Unknown {
        reason: String,
        wire_error: Option<KrwWireError>,
    },
}

/// Result returned by `cancel_order` on a KRW order client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KrwCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Pre-send, policy, approval, conflict, ledger, or configuration rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl KrwOrderError {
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

impl fmt::Display for KrwOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid krw order config: {reason}"),
            Self::PreSendRejected { reason } => write!(f, "krw order rejected pre-send: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "krw order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "krw order approval rejected: {reason}"),
            Self::Conflict(conflict) => write!(
                f,
                "krw payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "krw order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("krw order clock unavailable"),
        }
    }
}

impl std::error::Error for KrwOrderError {}
