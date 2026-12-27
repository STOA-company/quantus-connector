//! Guarded DBFI KR/US order and single-order cancel request/outcome domain types.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::dbfi::{
        env::{DbfiKrVenue, DbfiUsVenue},
        types::DbfiOrderType,
    },
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// Guarded DBFI KR/US new order request.
///
/// - KR supports `Limit` (`"00"`), `Market` (`"03"`, requires `market_reference_price`),
///   and `Close` (`"81"`, requires `allow_close_orders` + `market_reference_price`).
/// - US supports `Limit` (`"1"`) only, requires `allow_overseas` and `NASD`/`NYSE`/`AMEX` venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: DbfiOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub kr_venue: Option<DbfiKrVenue>,
    pub us_venue: Option<DbfiUsVenue>,
}

/// Guarded DBFI KR/US single-order cancel request bound to the original order's `IntentKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiCancelOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub kr_venue: Option<DbfiKrVenue>,
    pub us_venue: Option<DbfiUsVenue>,
    pub original_intent_key: IntentKey,
}

/// Receipt proving DBFI accepted a single order POST (`rsp_cd == "00000"` and positive `Out.OrdNo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderReceipt {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub order_type: DbfiOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub observed_at: UtcInstant,
}

/// Wire classification after a single `NoRetry` order submission POST to DBFI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbfiOrderDispatchOutcome {
    Accepted(DbfiOrderReceipt),
    /// Definite rejection carrying ONLY the sanitized broker `rsp_cd` (zero raw message/account/token).
    Rejected {
        code: String,
    },
    /// Failure proven to occur strictly before wire transmission (0 bytes sent to DBFI).
    NotSent {
        reason: String,
    },
    /// Uncertain dispatch (408/429/5xx, TCP drop, timeout, parse error, missing code/OrdNo,
    /// or ledger persistence failure). Must be reconciled, never blindly retried.
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::DbfiOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbfiOrderSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: DbfiOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Wire classification after a single `NoRetry` cancel POST to DBFI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbfiCancelDispatchOutcome {
    /// DBFI acknowledged the cancel POST (`rsp_cd == "00000"` + `Out.OrdNo`).
    /// ACK never proves final cancellation; recorded as `AttemptOutcome::Unknown` pending reconcile.
    CancelPendingReconcile {
        original_order_id: String,
        cancel_order_id: String,
        symbol: String,
        market: Market,
        quantity: Qty,
        observed_at: UtcInstant,
    },
    /// Definite rejection carrying ONLY the sanitized broker `rsp_cd` (zero raw message/account/token).
    Rejected { code: String },
    /// Failure proven to occur strictly before wire transmission (0 bytes sent to DBFI).
    NotSent { reason: String },
    /// Uncertain cancel outcome; reconcile before taking further action.
    Unknown { reason: String },
}

/// Result of calling [`crate::DbfiOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbfiCancelSubmitOutcome {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` cancel POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: DbfiCancelDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` already existed with the same payload fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}
