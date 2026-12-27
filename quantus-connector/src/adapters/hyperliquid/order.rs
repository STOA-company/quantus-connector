//! Hyperliquid order/cancel/approval domain types, client configuration, and dispatch outcomes.
use std::{fmt, sync::Arc};

use qb_types::{time::UtcInstant, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        account_binding::HlAccountBinding,
        env::{HlBuilderConfig, HlEnv, HlFeatureGate},
        errors::HlError,
        exposure::HlExposureTracker,
        nonce::HlNoncePool,
        order_evidence::{HlExposureEvidence, HlMarginModeEvidence, HlMarketPriceRef},
        order_plan::HlPlannedOrder,
        order_wire::{HlGrouping, HlOrderTypeSpec},
        precision::HlInstrumentSpec,
        signing::HlSignature,
    },
    order::{IntentKey, LedgerRecord, OrderSide},
};

/// Single Hyperliquid perpetual order submission request with mandatory bound market & exposure evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlNewOrderRequest {
    pub spec: HlInstrumentSpec,
    pub side: OrderSide,
    pub size: Decimal,
    pub limit_px: Decimal,
    /// Environment- and coin-bound fresh market reference price.
    pub market_ref: HlMarketPriceRef,
    /// Mandatory wallet- and coin-bound portfolio exposure snapshot (no `Option` bypass).
    pub exposure: HlExposureEvidence,
    /// Fresh proof that the trading wallet holds this coin in isolated margin. Required for every
    /// order that is not reduce-only; `None` keeps the risk-reducing exit path open.
    pub margin_mode: Option<HlMarginModeEvidence>,
    pub order_type: HlOrderTypeSpec,
    pub reduce_only: bool,
    pub grouping: HlGrouping,
    /// Optional explicit 128-bit hex `cloid` (bound into order fingerprint); when `None`, derived
    /// deterministically from `IntentKey`.
    pub cloid_override: Option<String>,
    /// Whether to attach the client's configured builder fee payload (`builder: { b, f }`).
    pub attach_builder: bool,
}

impl HlNewOrderRequest {
    /// Turns one planned leg into a submittable request backed by real wallet evidence. The planned
    /// position must still be the observed one.
    pub fn from_planned(
        planned: &HlPlannedOrder,
        exposure: HlExposureEvidence,
        margin_mode: Option<HlMarginModeEvidence>,
    ) -> Result<Self, HlError> {
        if planned.env != exposure.env
            || planned.account_id != exposure.account_id
            || planned.spec.coin != exposure.coin
            || planned.current_coin_position_sz != exposure.current_coin_position_sz
        {
            return Err(HlError::invalid_order("hl_plan_exposure_mismatch"));
        }
        Ok(Self {
            spec: planned.spec.clone(),
            side: planned.side,
            size: planned.size,
            limit_px: planned.limit_px,
            market_ref: HlMarketPriceRef::new(
                planned.env,
                planned.spec.coin.as_str(),
                planned.reference_px,
                planned.observed_at,
            )?,
            exposure,
            margin_mode,
            order_type: planned.order_type,
            reduce_only: planned.reduce_only,
            grouping: planned.grouping,
            cloid_override: None,
            attach_builder: planned.attach_builder,
        })
    }
}

/// Parent-linked cancel-by-OID request (`{"type": "cancel", "cancels": [{"a": asset, "o": oid}]}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlCancelRequest {
    pub parent_intent_key: IntentKey,
    /// The parent's ENTIRE unfilled remainder. Hyperliquid cancels whole orders only, so any other
    /// quantity is rejected before signing; shrinking an order needs a separately approved operation.
    pub full_remaining_qty: Qty,
    pub asset_index: u32,
    pub coin: String,
    pub oid: u64,
}

/// Parent-linked cancel-by-CLOID request (`{"type": "cancelByCloid", "cancels": [{"asset": asset, "cloid": cloid}]}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlCancelByCloidRequest {
    pub parent_intent_key: IntentKey,
    /// The parent's ENTIRE unfilled remainder. Hyperliquid cancels whole orders only, so any other
    /// quantity is rejected before signing; shrinking an order needs a separately approved operation.
    pub full_remaining_qty: Qty,
    pub asset_index: u32,
    pub coin: String,
    pub cloid: String,
}

/// Configuration for [`crate::HlOrderClient`] (fail-closed by default, bound to one wallet/vault).
#[derive(Clone)]
pub struct HlOrderClientConfig {
    pub env: HlEnv,
    pub account: HlAccountBinding,
    pub feature_gate: HlFeatureGate,
    pub signer_key_ref: String,
    pub builder: Option<HlBuilderConfig>,
    /// Maximum allowed portfolio gross leverage (defaults to `1.0`; values above `1.0` are rejected).
    pub max_gross_leverage: Decimal,
    pub base_url_override: Option<String>,
    pub allow_external_host: bool,
    /// Optional explicit nonce pool override; when `None`, `HlOrderClient::new` automatically binds
    /// the process-wide signer-scoped shared allocator for `(env, authorized_signer_address)`.
    pub nonce_pool: Option<Arc<HlNoncePool>>,
    /// Optional explicit exposure tracker override; when `None`, `HlOrderClient::new` binds the
    /// process-wide wallet-scoped shared tracker for `(env, trading_user_address)`.
    pub exposure_tracker: Option<Arc<HlExposureTracker>>,
    /// Instant since which this process is the only writer for the wallet (mandatory in live mode).
    pub exposure_owner_since: Option<UtcInstant>,
}

impl fmt::Debug for HlOrderClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlOrderClientConfig")
            .field("env", &self.env)
            .field("account", &self.account)
            .field("feature_gate", &self.feature_gate)
            .field("signer_key_ref", &"[REDACTED]")
            .field("builder", &self.builder)
            .field("max_gross_leverage", &self.max_gross_leverage)
            .field("has_override", &self.base_url_override.is_some())
            .field("allow_external_host", &self.allow_external_host)
            .finish()
    }
}

impl HlOrderClientConfig {
    /// Creates a fail-closed order client config (`hl_adapter_enabled = false`,
    /// `allow_real_orders = false`, `allow_mainnet_live = false`, `max_gross_leverage = 1.0`).
    pub fn new(env: HlEnv, account: HlAccountBinding, signer_key_ref: impl Into<String>) -> Self {
        Self {
            env,
            account,
            feature_gate: HlFeatureGate::disabled(),
            signer_key_ref: signer_key_ref.into(),
            builder: None,
            max_gross_leverage: Decimal::ONE,
            base_url_override: None,
            allow_external_host: false,
            nonce_pool: None,
            exposure_tracker: None,
            exposure_owner_since: None,
        }
    }

    pub const fn with_feature_gate(mut self, gate: HlFeatureGate) -> Self {
        self.feature_gate = gate;
        self
    }

    pub fn with_builder(mut self, builder: HlBuilderConfig) -> Self {
        self.builder = Some(builder);
        self
    }

    pub const fn with_max_gross_leverage(mut self, max_leverage: Decimal) -> Self {
        self.max_gross_leverage = max_leverage;
        self
    }

    pub fn with_base_url_override(mut self, origin: impl Into<String>) -> Self {
        self.base_url_override = Some(origin.into());
        self
    }

    pub const fn with_allow_external_host(mut self, allow: bool) -> Self {
        self.allow_external_host = allow;
        self
    }

    pub fn with_nonce_pool(mut self, pool: Arc<HlNoncePool>) -> Self {
        self.nonce_pool = Some(pool);
        self
    }

    pub fn with_exposure_tracker(mut self, tracker: Arc<HlExposureTracker>) -> Self {
        self.exposure_tracker = Some(tracker);
        self
    }

    /// Declares this process the single writer for the wallet since `since`. Set it only after the
    /// account generation was raised in the ledger, so that no previous owner can still claim.
    /// Exposure snapshots not later than `since` are refused for new exposure.
    /// Their exchange time must be more than 5 s past `since`: the exchange clock may lead ours.
    pub const fn with_exposure_owner_since(mut self, since: UtcInstant) -> Self {
        self.exposure_owner_since = Some(since);
        self
    }
}

/// Exchange response classification for a single submitted Hyperliquid order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlExchangeOrderStatus {
    Resting {
        oid: u64,
        cloid: Option<String>,
    },
    Filled {
        oid: u64,
        total_sz: Decimal,
        avg_px: Decimal,
        cloid: Option<String>,
        partial: bool,
    },
    /// Documented, well-formed Hyperliquid rejection (`status: "err"` or `statuses[0].error` string).
    Rejected {
        reason: String,
    },
    /// Ambiguous, malformed, duplicate-key, TIF-violating, or transport-uncertain response.
    PendingReconcile {
        reason: String,
    },
}

/// Result of [`crate::HlOrderClient::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlOrderSubmitOutcome {
    Dispatched {
        attempt_id: u64,
        cloid: String,
        nonce: u64,
        expires_after: u64,
        status: HlExchangeOrderStatus,
        record: Box<LedgerRecord>,
    },
    NotSent {
        attempt_id: u64,
        cloid: String,
        reason: String,
        record: Box<LedgerRecord>,
    },
    PersistenceUncertain {
        attempt_id: u64,
        cloid: String,
        nonce: u64,
        expires_after: u64,
        venue_status: HlExchangeOrderStatus,
        ledger_error: String,
        requires_reconcile: bool,
    },
    IdempotentReplay {
        cloid: String,
        record: Box<LedgerRecord>,
    },
}

/// Result of [`crate::HlOrderClient::cancel_order`] or [`crate::HlOrderClient::cancel_by_cloid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlCancelSubmitOutcome {
    Accepted {
        attempt_id: u64,
        nonce: u64,
        expires_after: u64,
        record: Box<LedgerRecord>,
    },
    Rejected {
        attempt_id: u64,
        nonce: u64,
        expires_after: u64,
        reason: String,
        record: Box<LedgerRecord>,
    },
    PendingReconcile {
        attempt_id: u64,
        nonce: u64,
        expires_after: u64,
        reason: String,
        record: Box<LedgerRecord>,
    },
    NotSent {
        attempt_id: u64,
        reason: String,
        record: Box<LedgerRecord>,
    },
    PersistenceUncertain {
        attempt_id: u64,
        nonce: u64,
        expires_after: u64,
        detail: String,
        ledger_error: String,
        requires_reconcile: bool,
    },
    AlreadyRecorded {
        record: Box<LedgerRecord>,
    },
}

/// Signed offline `/exchange` approval envelope (`ApproveBuilderFee`, `ApproveAgent`).
#[derive(Clone, PartialEq, Eq)]
pub struct HlSignedExchangeEnvelope {
    pub nonce: u64,
    pub signer_address: String,
    pub signature: HlSignature,
    pub body: serde_json::Value,
}

impl fmt::Debug for HlSignedExchangeEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlSignedExchangeEnvelope")
            .field("nonce", &self.nonce)
            .field("signer_address", &self.signer_address)
            .field("signature", &"[REDACTED]")
            .field("body", &"[REDACTED]")
            .finish()
    }
}

/// Target descriptor for reconciling a single Hyperliquid order via `orderStatus` + `userFillsByTime`.
///
/// Carries the original approved [`HlNewOrderRequest`] (and optional [`HlBuilderConfig`]) so
/// reconciliation independently recomputes the exact approved payload fingerprint against the
/// adapter's bound environment, mode, and wallet before querying or resolving any ledger record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlReconcileTarget {
    pub intent_key: IntentKey,
    pub account: HlAccountBinding,
    pub original_request: HlNewOrderRequest,
    pub builder: Option<HlBuilderConfig>,
    pub oid: Option<u64>,
}
