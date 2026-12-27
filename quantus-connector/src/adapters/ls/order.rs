//! Guarded LS Securities KR/US order and single-order cancel request/outcome domain types.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::ls::{env::LsUsVenue, types::LsOrderType},
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// Guarded LS KR/US new order request.
///
/// - KR supports `Limit` (`"00"`) and `Market` (`"03"`, requires `market_reference_price`).
/// - US supports `Limit` (`"00"`) only, requires `allow_overseas`, `us_venue` (`NYSE`/`NASDAQ`),
///   and an explicit broker trading date `ord_dt` (`YYYYMMDD`) for subsequent `COSAQ00102` reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: LsOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub us_venue: Option<LsUsVenue>,
    pub ord_dt: Option<String>,
}

/// Guarded LS KR/US single-order cancel request bound to the original order's `IntentKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsCancelOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub us_venue: Option<LsUsVenue>,
    pub ord_dt: Option<String>,
    pub original_intent_key: IntentKey,
}

/// Receipt proving LS accepted a single order POST (HTTP 200, all-zero `rsp_cd`, positive `OrdNo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsOrderReceipt {
    /// Canonical positive LS order ID (leading zeros stripped, identical to ledger `vendor_id`).
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub order_type: LsOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub ord_dt: Option<String>,
    pub observed_at: UtcInstant,
}

/// Wire classification after a single `NoRetry` order submission POST to LS Securities.
///
/// Per `` and LS official TR guide (`20261007070834325`), non-zero write `rsp_cd` values
/// are never classified as definite non-acceptance; they remain `Unknown` pending reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsOrderDispatchOutcome {
    Accepted(LsOrderReceipt),
    /// Failure proven to occur strictly before wire transmission (0 bytes sent to LS).
    NotSent {
        reason: String,
    },
    /// Uncertain dispatch (non-200 HTTP, non-zero `rsp_cd`, TCP drop, timeout, parse error,
    /// missing/invalid `OrdNo`, or ledger write failure). Must be reconciled, never retried.
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::LsOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsOrderSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: LsOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Wire classification after a single `NoRetry` cancel POST to LS Securities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsCancelDispatchOutcome {
    /// LS acknowledged the cancel POST (HTTP 200, all-zero `rsp_cd`, positive `OrdNo`).
    /// Recorded via `CancelLedgerPort::mark_cancel_sent` with the canonical broker cancel ID so
    /// acknowledged cancels do not freeze the account; final cancellation is still proven via reconcile.
    CancelPendingReconcile {
        original_order_id: String,
        cancel_order_id: String,
        symbol: String,
        market: Market,
        quantity: Qty,
        observed_at: UtcInstant,
    },
    /// Failure proven to occur strictly before wire transmission (0 bytes sent to LS).
    NotSent { reason: String },
    /// Uncertain cancel outcome; reconcile before taking further action.
    Unknown { reason: String },
}

/// Result of calling [`crate::LsOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsCancelSubmitOutcome {
    /// Atomic `claim_cancel_sending` succeeded and at most one `NoRetry::send` cancel POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: LsCancelDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}
