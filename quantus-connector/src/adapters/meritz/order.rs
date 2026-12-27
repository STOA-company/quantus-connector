//! Meritz KR/US new-order, modify-order, and cancel-order requests, receipts, and submit outcomes.
use qb_types::{time::UtcInstant, Price, Qty};

use crate::{
    adapters::meritz::{
        env::MeritzUsVenue, types::MeritzOrderType, write_errors::MeritzWriteRejectKind,
    },
    core::Market,
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// New KR or US limit order request for [`crate::MeritzOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: MeritzOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub us_venue: Option<MeritzUsVenue>,
}

/// KR or US limit-order modification request for [`crate::MeritzOrderClient::modify_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzModifyOrderRequest {
    pub original_intent_key: IntentKey,
    pub original_order_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: MeritzOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub order_date: Option<String>,
    pub us_venue: Option<MeritzUsVenue>,
}

/// KR or US single-order cancel request for [`crate::MeritzOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub original_order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub order_date: Option<String>,
    pub us_venue: Option<MeritzUsVenue>,
}

/// Receipt returned when Meritz accepts a new or modified order (`rsp_cd="0001"`, `warn_cls_code="0"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzOrderReceipt {
    pub order_id: String,
    pub original_order_id: Option<String>,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub quantity: Qty,
    pub price: Price,
    pub observed_at: UtcInstant,
}

/// Receipt returned when Meritz accepts a single-order cancel (`rsp_cd="0001"`, `warn_cls_code="0"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzCancelReceipt {
    pub cancel_order_id: String,
    pub original_order_id: String,
    pub symbol: String,
    pub market: Market,
    pub quantity: Qty,
    pub observed_at: UtcInstant,
}

/// Wire dispatch outcome for new-order or modify-order submission (zero retries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeritzOrderDispatchOutcome {
    Accepted(MeritzOrderReceipt),
    Rejected {
        kind: MeritzWriteRejectKind,
        code: String,
    },
    Unknown {
        reason: String,
    },
}

/// Ledger-backed result of [`crate::MeritzOrderClient::submit_order`] or `modify_order`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeritzOrderSubmitOutcome {
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: MeritzOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
}

/// Wire dispatch outcome for cancel-order submission (zero retries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeritzCancelDispatchOutcome {
    Accepted(MeritzCancelReceipt),
    Rejected {
        kind: MeritzWriteRejectKind,
        code: String,
    },
    Unknown {
        reason: String,
    },
}

/// Ledger-backed result of [`crate::MeritzOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeritzCancelSubmitOutcome {
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: MeritzCancelDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
}
