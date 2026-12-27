//! OKX V5 order request, outcome, prepared wire, and error domain types.
use std::fmt;

use rust_decimal::Decimal;

use crate::{
    adapters::okx_order_rwa::OkxRwaOrderSpec,
    order::{LedgerRecord, OrderSide},
    order_gate::PayloadConflict,
};

/// OKX V5 order execution type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxOrderType {
    Limit,
    Market,
    Ioc,
}

impl OkxOrderType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Market => "market",
            Self::Ioc => "ioc",
        }
    }
}

/// Explicit quantity unit for OKX spot market orders (`tgtCcy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxSpotTgtCcy {
    BaseCcy,
    QuoteCcy,
}

impl OkxSpotTgtCcy {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::BaseCcy => "base_ccy",
            Self::QuoteCcy => "quote_ccy",
        }
    }
}

/// Margin mode for OKX SWAP (linear perpetual) orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxSwapMarginMode {
    Cross,
    Isolated,
}

impl OkxSwapMarginMode {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Cross => "cross",
            Self::Isolated => "isolated",
        }
    }
}

/// Optional OKX SWAP position side (`posSide`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxPosSide {
    Long,
    Short,
    Net,
}

impl OkxPosSide {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Net => "net",
        }
    }
}

/// Market-specific order fields separating Spot (measured `acctLv` only) from SWAP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOrderMarketSpec {
    Spot {
        tgt_ccy: Option<OkxSpotTgtCcy>,
    },
    Swap {
        margin_mode: OkxSwapMarginMode,
        reduce_only: bool,
        pos_side: Option<OkxPosSide>,
    },
}

/// Attached TP/SL protective exit trigger (must never contain broker `tag`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxAttachAlgoOrder {
    pub tp_trigger_px: Option<Decimal>,
    pub sl_trigger_px: Option<Decimal>,
}

/// New OKX order submission request (single or batch row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxNewOrderRequest {
    pub inst_id: String,
    pub market_spec: OkxOrderMarketSpec,
    pub side: OrderSide,
    pub order_type: OkxOrderType,
    pub sz: Decimal,
    pub px: Option<Decimal>,
    /// Quote-currency reference price per 1 unit of `sz` for unpriced `Market` orders
    /// (Spot `base_ccy`: quote price per 1 base unit; Swap: quote notional per 1 contract).
    /// Used exclusively for policy `max_notional` checks and approval fingerprinting;
    /// never serialized onto OKX wire JSON.
    pub market_reference_px: Option<Decimal>,
    pub cl_ord_id: Option<String>,
    pub attach_algo_ords: Vec<OkxAttachAlgoOrder>,
    /// Any caller-provided tag override attempt is strictly rejected by before send.
    pub caller_tag_override: Option<String>,
    /// Optional caller-expected canonical RWA metadata verified before send when an RWA guard
    /// is configured on [`crate::OkxOrderClient`] or [`crate::OkxOAuthOrderGate`].
    /// Never serialized onto OKX wire JSON.
    pub rwa_spec: Option<OkxRwaOrderSpec>,
}

/// Simple cancel request for `POST /api/v5/trade/cancel-order` (never includes `tag`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxCancelOrderRequest {
    pub inst_id: String,
    pub ord_id: Option<String>,
    pub cl_ord_id: Option<String>,
}

/// Sealed serialized OKX order wire payload subject to mandatory pre-send verification.
///
/// External crates cannot construct or mutate [`OkxPreparedOrderWire`] via struct literals:
///
/// ```compile_fail,E0451
/// use quantus_connector::OkxPreparedOrderWire;
/// fn forge() -> OkxPreparedOrderWire {
///     OkxPreparedOrderWire {
///         path: "/api/v5/trade/order".to_owned(),
///         is_batch: false,
///         broker_id_header: Some("CODE".to_owned()),
///         body: Vec::new(),
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxPreparedOrderWire {
    pub(crate) path: String,
    pub(crate) is_batch: bool,
    pub(crate) broker_id_header: Option<String>,
    pub(crate) body: Vec<u8>,
}

impl OkxPreparedOrderWire {
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn is_batch(&self) -> bool {
        self.is_batch
    }

    pub fn broker_id_header(&self) -> Option<&str> {
        self.broker_id_header.as_deref()
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

/// Per-row outcome of an OKX single or batch order submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOrderRowOutcome {
    Accepted {
        ord_id: String,
        cl_ord_id: Option<String>,
    },
    Rejected {
        s_code: String,
        s_msg: String,
    },
    Unknown {
        reason: String,
    },
}

/// Dispatch result after a single `NoRetry::send` POST to OKX.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOrderDispatchOutcome {
    Single(OkxOrderRowOutcome),
    Batch(Vec<OkxOrderRowOutcome>),
    Unknown { reason: String },
}

/// Dispatch result for `POST /api/v5/trade/cancel-order`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxCancelOutcome {
    CancelAck {
        ord_id: Option<String>,
        cl_ord_id: Option<String>,
    },
    Rejected {
        s_code: String,
        s_msg: String,
    },
    Unknown {
        reason: String,
    },
}

/// Result of calling [`crate::OkxOrderClient::submit_order`] or
/// [`crate::OkxOrderClient::submit_batch_orders`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOrderSubmitOutcome {
    /// A new ledger claim succeeded and at most one `NoRetry::send` POST was executed.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: OkxOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// The economic intent key already existed with the same payload fingerprint; 0 POSTs sent.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Result of calling [`crate::OkxOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxCancelSubmitOutcome {
    /// A new ledger claim succeeded and at most one `NoRetry::send` cancel POST was executed.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: OkxCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    /// The economic intent key already existed with the same payload fingerprint; 0 POSTs sent.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error raised by
/// [`crate::OkxOrderClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl OkxOrderError {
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

impl fmt::Display for OkxOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid okx order config: {reason}"),
            Self::PreSendRejected { reason } => write!(f, "okx order rejected pre-send: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "okx order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "okx order approval rejected: {reason}"),
            Self::Conflict(conflict) => write!(
                f,
                "okx payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "okx order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("okx order clock unavailable"),
        }
    }
}

impl std::error::Error for OkxOrderError {}
