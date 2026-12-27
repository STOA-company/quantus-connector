//! Bitget V2/V3 order, cancel, TP/SL protection, margin/leverage requests and outcomes.
use std::fmt;

use rust_decimal::Decimal;

use crate::{
    adapters::bitget::{
        errors::{BitgetErrorKind, BitgetRateLimitInfo},
        types::{
            BitgetExitKind, BitgetHoldSide, BitgetMarginMode, BitgetOrderUnit, BitgetPlanType,
        },
    },
    order::{IntentKey, LedgerRecord, OrderSide, OrderType, TimeInForce},
    order_gate::PayloadConflict,
};

/// Single-order placement request for Bitget Spot/Linear (V2 Classic or V3 UTA).
///
/// For Spot market BUY, `qty` is the **quote budget** (e.g. USDT) and
/// `market_reference_price` MUST be `None`. For Spot market SELL and Linear market orders, `qty`
/// is **base quantity** and `market_reference_price` is required strictly for policy notional
/// checks (never serialized onto Bitget wire JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub qty: Decimal,
    pub price: Option<Decimal>,
    pub time_in_force: Option<TimeInForce>,
    pub margin_mode: BitgetMarginMode,
    pub reduce_only: bool,
    /// Optional attached TP trigger validated pre-flight on linear entry orders.
    pub tp_px: Option<Decimal>,
    /// Optional attached SL trigger validated pre-flight on linear entry orders.
    pub sl_px: Option<Decimal>,
    pub client_oid: Option<String>,
    pub market_reference_price: Option<Decimal>,
}

impl BitgetNewOrderRequest {
    pub fn limit(symbol: impl Into<String>, side: OrderSide, qty: Decimal, price: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Limit,
            qty,
            price: Some(price),
            time_in_force: Some(TimeInForce::Gtc),
            margin_mode: BitgetMarginMode::Crossed,
            reduce_only: false,
            tp_px: None,
            sl_px: None,
            client_oid: None,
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
            margin_mode: BitgetMarginMode::Crossed,
            reduce_only: false,
            tp_px: None,
            sl_px: None,
            client_oid: None,
            market_reference_price: None,
        }
    }

    pub fn with_time_in_force(mut self, tif: TimeInForce) -> Self {
        self.time_in_force = Some(tif);
        self
    }

    pub fn with_margin_mode(mut self, margin_mode: BitgetMarginMode) -> Self {
        self.margin_mode = margin_mode;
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

    pub fn with_client_oid(mut self, client_oid: impl Into<String>) -> Self {
        self.client_oid = Some(client_oid.into());
        self
    }

    pub fn with_market_reference_price(mut self, ref_price: Decimal) -> Self {
        self.market_reference_price = Some(ref_price);
        self
    }
}

/// Single-order cancellation request pre-bound to the original [`LedgerRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub symbol: String,
    pub order_id: String,
}

impl BitgetCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
    ) -> Self {
        Self {
            original_intent_key,
            symbol: symbol.into(),
            order_id: order_id.into(),
        }
    }
}

/// Linear Classic V2 protective TP/SL exit order (`POST /api/v2/mix/order/place-tpsl-order`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetAttachedExitRequest {
    pub parent_intent_key: IntentKey,
    pub parent_order_id: String,
    pub parent_client_oid: String,
    pub symbol: String,
    /// Original entry order side (`buy` or `sell`), transmitted as `holdSide` per the reference client.
    pub entry_side: OrderSide,
    pub exit_kind: BitgetExitKind,
    /// Unprotected filled quantity delta floored to contract lot step.
    pub qty: Decimal,
    /// Cumulative parent fill quantity used for deterministic `protection_client_oid`.
    pub cumulative_filled_qty: Decimal,
    pub trigger_price: Decimal,
    pub client_oid: Option<String>,
    /// Prior protective exit intent keys for `(parent_intent_key, exit_kind)` verified in ledger.
    pub prior_exit_intent_keys: Vec<IntentKey>,
    /// Optional non-negative external/pre-migration protected qty (e.g. from the reference client).
    pub already_protected_qty: Decimal,
}

/// Cancel request for one Linear Classic V2 TP/SL plan order (`cancel-plan-order`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetCancelAlgoOrderRequest {
    pub original_exit_intent_key: IntentKey,
    pub symbol: String,
    pub algo_id: String,
    pub plan_type: BitgetPlanType,
}

/// Linear Classic V2 per-symbol margin mode update (`POST /api/v2/mix/account/set-margin-mode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetSetMarginModeRequest {
    pub symbol: String,
    pub margin_mode: BitgetMarginMode,
}

/// Linear Classic V2 per-symbol leverage update (`POST /api/v2/mix/account/set-leverage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetSetLeverageRequest {
    pub symbol: String,
    pub leverage: Decimal,
    pub margin_mode: BitgetMarginMode,
    pub hold_side: Option<BitgetHoldSide>,
}

/// Dispatch result after Bitget order placement (`NoRetry`, fail-closed on ambiguous codes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetOrderDispatchOutcome {
    Accepted {
        order_id: String,
        client_oid: String,
        unit: BitgetOrderUnit,
        requested_base_qty: Option<Decimal>,
        requested_quote_amount: Option<Decimal>,
        attached_exits_pending: bool,
        used_uta_v3: bool,
    },
    Rejected {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

/// Result of [`crate::BitgetOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BitgetOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
        unit: BitgetOrderUnit,
        requested_base_qty: Option<Decimal>,
        requested_quote_amount: Option<Decimal>,
    },
}

/// Dispatch result after Bitget order cancellation.
///
/// An exchange cancel ACK is NEVER final cancellation proof; it returns
/// [`Self::CancelPendingReconcile`] until read reconciliation confirms closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        used_uta_v3: bool,
    },
    Rejected {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

/// Result of [`crate::BitgetOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BitgetCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result for `place-tpsl-order`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetAlgoDispatchOutcome {
    Accepted {
        algo_id: String,
        client_oid: String,
        plan_type: BitgetPlanType,
    },
    Rejected {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

/// Result of [`crate::BitgetOrderClient::submit_attached_exit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetAlgoSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BitgetAlgoDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result for `cancel-plan-order` after checking per-item `successList`/`failureList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetCancelAlgoOutcome {
    CancelPendingReconcile {
        algo_id: String,
    },
    Rejected {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

/// Result of [`crate::BitgetOrderClient::cancel_algo_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetCancelAlgoSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: BitgetCancelAlgoOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Dispatch result for `set-margin-mode` and `set-leverage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetAccountSettingOutcome {
    Applied {
        symbol: String,
    },
    Rejected {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

/// Explicit pre-send, policy, approval, conflict, ledger, or config error from `BitgetOrderClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitgetOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl BitgetOrderError {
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

impl fmt::Display for BitgetOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid bitget order config: {reason}"),
            Self::PreSendRejected { reason } => {
                write!(f, "bitget order rejected pre-send: {reason}")
            }
            Self::PolicyRejected { reason } => write!(f, "bitget order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "bitget order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "bitget payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "bitget order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("bitget order clock unavailable"),
        }
    }
}

impl std::error::Error for BitgetOrderError {}
