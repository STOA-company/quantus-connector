//! Guarded KB Securities KR/US order and single-order cancel request and outcome domain types.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::kb::env::KbUsVenue,
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// Supported KB order types (`Market` is unconditionally rejected with 0 HTTP; KB accepts limit only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KbOrderType {
    Limit,
    Market,
}

impl KbOrderType {
    pub(crate) const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
        }
    }
}

/// Guarded KB Securities KR (`ssam1801`/`ssam1802`) or US (`skam2101`) new order request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: KbOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub us_venue: Option<KbUsVenue>,
}

impl KbNewOrderRequest {
    pub fn limit(symbol: impl Into<String>, side: OrderSide, quantity: Qty, price: Price) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: KbOrderType::Limit,
            quantity,
            price: Some(price),
            us_venue: None,
        }
    }

    pub fn market(symbol: impl Into<String>, side: OrderSide, quantity: Qty) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: KbOrderType::Market,
            quantity,
            price: None,
            us_venue: None,
        }
    }

    pub fn with_us_venue(mut self, venue: KbUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}

/// Guarded KB Securities KR (`ssam1806`) or US (`skam2102`) single-order cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbCancelOrderRequest {
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub us_venue: Option<KbUsVenue>,
    pub original_intent_key: IntentKey,
}

impl KbCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
        quantity: Qty,
    ) -> Self {
        Self {
            order_id: order_id.into(),
            symbol: symbol.into(),
            quantity,
            us_venue: None,
            original_intent_key,
        }
    }

    pub fn with_us_venue(mut self, venue: KbUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}

/// Receipt proving KB accepted a single limit order POST (`resultCode == "200"`, `processFlag == "A"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbOrderReceipt {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub quantity: Qty,
    pub price: Price,
    pub observed_at: UtcInstant,
}

/// Wire classification after a single `NoRetry` order POST to KB (`/api/v1/{tr}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KbOrderDispatchOutcome {
    Accepted(KbOrderReceipt),
    /// Reserved explicit refusal variant. KB B2C REST classifies all `processFlag != "A"`
    /// responses fail-closed as `Unknown` pending reconciliation.
    Rejected {
        process_code: String,
        reason: String,
    },
    /// Proven pre-wire abort (0 bytes transmitted to KB).
    NotSent {
        reason: String,
    },
    /// Uncertain dispatch (`processFlag != "A"` including `"B"`, non-200 HTTP, 3xx redirect,
    /// TCP drop, timeout, identity mismatch, or ledger persistence failure). Must be reconciled, never retried.
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::KbOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KbOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KbOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Wire classification after a guarded KB cancel attempt (`ssam1806` / `skam2102`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KbCancelDispatchOutcome {
    /// KB acknowledged the cancel POST (`processFlag == "A"` + `ordr_no`).
    /// `mark_cancel_sent` persists the acceptance and releases the sending lease.
    CancelPendingReconcile {
        original_order_id: String,
        cancel_order_id: String,
        symbol: String,
        market: Market,
        quantity: Qty,
        observed_at: UtcInstant,
    },
    /// Proven pre-wire abort after ledger claim (e.g. post-claim `SSQM2341` detected partial fill
    /// or `Observed::Unknown`, aborting with 0 cancel POSTs and finalizing `LedgerState::NotSent`).
    NotSent { reason: String },
    /// Uncertain cancel outcome; reconcile before taking further action.
    Unknown { reason: String },
}

/// Result of calling [`crate::KbOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KbCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: KbCancelDispatchOutcome,
        /// Ledger record if available. Acceptance can be durable even if the follow-up read fails.
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}
