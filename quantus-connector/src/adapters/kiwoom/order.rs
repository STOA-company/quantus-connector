//! Guarded Kiwoom limit order and single-order cancel request/outcome domain types.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::kiwoom::{env::KiwoomUsVenue, types::KiwoomOrderType},
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// Guarded KR/US new order request (`KiwoomOrderType::Limit` only; `Market`/`Close` rejected pre-send).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: KiwoomOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub us_venue: Option<KiwoomUsVenue>,
}

/// Guarded KR/US single-order cancel request bound to the original order's ledger `IntentKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomCancelOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub us_venue: Option<KiwoomUsVenue>,
    pub original_intent_key: IntentKey,
}

/// Receipt proving Kiwoom accepted a single limit order POST (`return_code == 0` and valid `ord_no`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomOrderReceipt {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub quantity: Qty,
    pub price: Price,
    pub observed_at: UtcInstant,
}

/// Wire classification after a single `NoRetry` order submission POST to Kiwoom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiwoomOrderDispatchOutcome {
    Accepted(KiwoomOrderReceipt),
    /// Definite vendor rejection with integer `return_code` (never `0` or `1999`; zero raw vendor text).
    Rejected {
        return_code: i64,
    },
    /// Uncertain dispatch (`1999`, non-integer/missing `return_code`, HTTP != 200, TCP drop, invalid ack,
    /// or ledger outcome persistence failure). Must be reconciled, never blindly retried.
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::KiwoomOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiwoomOrderSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` POST was executed.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KiwoomOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Wire classification after a single `NoRetry` cancel POST (`kt10003` / `ust20003`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiwoomCancelDispatchOutcome {
    /// Broker accepted the cancel POST with matching `cncl_qty`/`cncl_ord_qty`.
    /// A cancel ACK does NOT prove final cancellation; recorded as `Unknown` pending reconciliation.
    CancelPendingReconcile {
        original_order_id: String,
        cancel_order_id: String,
        symbol: String,
        market: Market,
        quantity: Qty,
        observed_at: UtcInstant,
    },
    /// Definite vendor rejection with integer `return_code` (never `0` or `1999`; zero raw vendor text).
    Rejected { return_code: i64 },
    /// Uncertain cancel outcome; reconcile before taking further action.
    Unknown { reason: String },
}

/// Result of calling [`crate::KiwoomOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiwoomCancelSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` cancel POST was executed.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KiwoomCancelDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}
