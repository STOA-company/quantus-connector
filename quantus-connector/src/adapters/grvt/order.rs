//! GRVT guarded order and cancel domain types, outcomes, configuration, and errors.
use std::fmt;

use qb_types::Secret;
use rust_decimal::Decimal;

use crate::{
    adapters::grvt::{
        env::{grvt_normalize_address, GrvtEnv},
        errors::{GrvtErrorKind, GrvtOrderStatus, GrvtRejectReason},
        http::GrvtEndpointOverrides,
        read::{GrvtInstrumentSpec, GrvtMarginMode},
    },
    core::is_clean_text,
    order::{IntentKey, LedgerRecord, OrderSide},
    order_gate::PayloadConflict,
};

/// Time-in-force instruction for GRVT limit orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtTimeInForce {
    GoodTillTime,
    ImmediateOrCancel,
}

impl GrvtTimeInForce {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::GoodTillTime => "GOOD_TILL_TIME",
            Self::ImmediateOrCancel => "IMMEDIATE_OR_CANCEL",
        }
    }
}

/// Supported GRVT perpetual order execution types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtOrderKind {
    Limit {
        limit_price: Decimal,
        time_in_force: GrvtTimeInForce,
    },
    /// Protected market order transmitted as an IOC limit bounded by `market_reference_price`
    /// and `slippage_bps` (default `50`, max `1000`).
    ProtectedMarketIoc { slippage_bps: Option<u16> },
}

/// Optional OTO/OTOCO protective exit prices attached to an opening GRVT order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtAttachedTpSl {
    pub tp_price: Option<Decimal>,
    pub sl_price: Option<Decimal>,
}

impl GrvtAttachedTpSl {
    pub const fn is_active(&self) -> bool {
        self.tp_price.is_some() || self.sl_price.is_some()
    }
}

/// Guarded GRVT new-order submission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtNewOrderRequest {
    pub sub_account_id: String,
    pub instrument: String,
    pub instrument_spec: GrvtInstrumentSpec,
    pub margin_mode: GrvtMarginMode,
    pub side: OrderSide,
    pub kind: GrvtOrderKind,
    pub size: Decimal,
    pub reduce_only: bool,
    /// Mandatory positive reference price per 1 base unit for `ProtectedMarketIoc` notional
    /// checks and slippage bound calculation. Bound to `PayloadFingerprint`; NEVER serialized.
    pub market_reference_price: Option<Decimal>,
    pub attached_tp_sl: Option<GrvtAttachedTpSl>,
    /// When `true`, attaches `builder` + `builder_fee = "0"` and signs `OrderWithBuilderFee`.
    pub include_builder_tag: bool,
    /// Optional caller override rejected pre-send whenever non-zero or non-decimal.
    pub builder_fee_override: Option<String>,
    /// Optional caller client key mapped via `grvt_client_order_id`; defaults to `IntentKey`.
    pub client_key_override: Option<String>,
}

/// Guarded GRVT single-order cancellation request bound to a persisted original intent record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtCancelOrderRequest {
    pub sub_account_id: String,
    pub instrument: String,
    pub original_intent_key: IntentKey,
    pub order_id: String,
}

/// Attached TP/SL trigger order receipt parsed from `/full/v2/bulk_orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtAttachedOrderReceipt {
    pub trigger_type: String,
    pub client_order_id: String,
    pub order_id: Option<String>,
}

/// Classified outcome of dispatching a GRVT new order (single or TP/SL bulk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtOrderDispatchOutcome {
    Accepted {
        order_id: String,
        client_order_id: String,
        status: GrvtOrderStatus,
        attached: Vec<GrvtAttachedOrderReceipt>,
    },
    Pending {
        order_id: Option<String>,
        client_order_id: String,
        attached: Vec<GrvtAttachedOrderReceipt>,
    },
    Rejected {
        kind: GrvtErrorKind,
        code: Option<i64>,
        reject_reason: Option<GrvtRejectReason>,
    },
    Unknown {
        reason: String,
    },
}

/// Result of [`crate::GrvtOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: GrvtOrderDispatchOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Classified outcome of `POST /full/v1/cancel_order`.
///
/// An exchange cancel ACK never proves final cancellation and is always represented as
/// `CancelPendingReconcile` (persisted as `Unknown` in the ledger until read reconciliation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtCancelOutcome {
    CancelPendingReconcile {
        order_id: String,
        reason: String,
    },
    Rejected {
        kind: GrvtErrorKind,
        code: Option<i64>,
    },
    Unknown {
        reason: String,
    },
}

/// Result of [`crate::GrvtOrderClient::cancel_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtCancelSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: GrvtCancelOutcome,
        record: Option<Box<LedgerRecord>>,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Configuration for [`crate::GrvtOrderClient`]. Secrets are redacted from `Debug`.
pub struct GrvtOrderClientConfig {
    pub env: GrvtEnv,
    pub api_key: Secret<String>,
    pub signer_address: String,
    pub signer_key_ref: String,
    pub builder_account_id: String,
    pub endpoint_overrides: Option<GrvtEndpointOverrides>,
}

impl fmt::Debug for GrvtOrderClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtOrderClientConfig")
            .field("env", &self.env)
            .field("api_key", &"[REDACTED]")
            .field("signer_address", &self.signer_address)
            .field("signer_key_ref", &"[REDACTED]")
            .field("builder_account_id", &self.builder_account_id)
            .field("has_overrides", &self.endpoint_overrides.is_some())
            .finish()
    }
}

impl GrvtOrderClientConfig {
    pub fn new(
        env: GrvtEnv,
        api_key: Secret<String>,
        signer_address: impl Into<String>,
        signer_key_ref: impl Into<String>,
        builder_account_id: impl Into<String>,
    ) -> Self {
        Self {
            env,
            api_key,
            signer_address: signer_address.into(),
            signer_key_ref: signer_key_ref.into(),
            builder_account_id: builder_account_id.into(),
            endpoint_overrides: None,
        }
    }

    pub fn with_endpoint_overrides(mut self, overrides: GrvtEndpointOverrides) -> Self {
        self.endpoint_overrides = Some(overrides);
        self
    }

    pub(crate) fn validate_and_normalize(&self) -> Result<(String, String), GrvtOrderError> {
        if self.env != GrvtEnv::Testnet {
            return Err(GrvtOrderError::invalid_config("grvt_live_mode_forbidden"));
        }
        if self.api_key.expose().trim().is_empty() {
            return Err(GrvtOrderError::invalid_config("grvt_empty_api_key"));
        }
        if !is_clean_text(&self.signer_key_ref) {
            return Err(GrvtOrderError::invalid_config(
                "grvt_invalid_signer_key_ref",
            ));
        }
        let signer = grvt_normalize_address(&self.signer_address)
            .ok_or_else(|| GrvtOrderError::invalid_config("grvt_invalid_signer_address"))?;
        let builder = grvt_normalize_address(&self.builder_account_id)
            .ok_or_else(|| GrvtOrderError::invalid_config("grvt_invalid_builder_address"))?;
        Ok((signer, builder))
    }
}

/// Pre-send, policy, approval, conflict, ledger, or configuration error for [`crate::GrvtOrderClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtOrderError {
    InvalidConfig { reason: String },
    PreSendRejected { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl GrvtOrderError {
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

impl fmt::Display for GrvtOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid grvt order config: {reason}"),
            Self::PreSendRejected { reason } => write!(f, "grvt order rejected pre-send: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "grvt order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => {
                write!(f, "grvt order approval rejected: {reason}")
            }
            Self::Conflict(conflict) => write!(
                f,
                "grvt payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "grvt order ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("grvt order clock unavailable"),
        }
    }
}

impl std::error::Error for GrvtOrderError {}
