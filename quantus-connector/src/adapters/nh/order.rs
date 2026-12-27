//! Guarded NH KR/US cash limit order and single-order cancel request/outcome domain types.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::nh::env::NhKrVenue,
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide, OrderType},
};

/// Guarded NH KR/US new order request (cash limit orders only; market orders rejected 0-HTTP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub kr_venue: Option<NhKrVenue>,
}

/// Guarded NH KR/US single-order cancel request bound to the original order's `IntentKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhCancelOrderRequest {
    /// Exact original vendor order ID (`"mkt:<digits>"` for KR, `"us:<digits>"` for US).
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub original_intent_key: IntentKey,
}

/// Receipt proving NH accepted a single cash limit order POST (`mkt:<no>` or `us:<no>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhOrderReceipt {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub quantity: Qty,
    pub price: Price,
    pub kr_venue: Option<NhKrVenue>,
    pub observed_at: UtcInstant,
}

/// Wire classification after a single `NoRetry` order submission POST to NH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NhOrderDispatchOutcome {
    Accepted(NhOrderReceipt),
    /// Definite pre-dispatch rejection with a fixed request/auth or rate-limit code.
    Rejected {
        code: String,
    },
    /// Failure proven strictly before wire transmission (0 bytes sent to NH).
    NotSent {
        reason: String,
    },
    /// Uncertain dispatch (undocumented `rsp_cd`, missing order number, ambiguous HTTP error, TCP drop,
    /// timeout, or ledger record failure). Reconcile before retrying; never blindly resend.
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::NhOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NhOrderSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: NhOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Wire classification after a single `NoRetry` cancel POST to NH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NhCancelDispatchOutcome {
    /// NH acknowledged the cancel POST (`mkt:<no>` or `us:<no>`).
    /// Recorded in the ledger with `"nh-cxl-"` `client_order_id` and `"cancel:<id>"` `vendor_id`
    /// so normal cancels do not freeze the account while staying 100% blocked as original targets.
    CancelPendingReconcile {
        original_order_id: String,
        cancel_order_id: String,
        symbol: String,
        market: Market,
        quantity: Qty,
        observed_at: UtcInstant,
    },
    /// Definite pre-dispatch rejection with a fixed request/auth or rate-limit code.
    Rejected { code: String },
    /// Failure proven strictly before wire transmission (0 bytes sent to NH).
    NotSent { reason: String },
    /// Uncertain cancel outcome; reconcile before taking further action.
    Unknown { reason: String },
}

/// Result of calling [`crate::NhOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NhCancelSubmitOutcome {
    /// Atomic `claim_cancel_sending` succeeded and at most one cancel POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: NhCancelDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}
