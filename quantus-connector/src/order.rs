//! Order intent identity, payload fingerprinting, double-evidence records, and ledger port trait.
use std::{fmt, future::Future};

use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    core::{is_clean_text, parse_strict_decimal, Market, Mode, Product, Scope, Venue},
    order_gate::OrderGateError,
    reconcile::ReconcileSnapshot,
};

/// Order direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        }
    }
}

/// Order execution type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum OrderType {
    Limit,
    Market,
}

impl OrderType {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
        }
    }
}

/// Order time-in-force instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TimeInForce {
    Gtc,
    Ioc,
    Fok,
    Day,
}

impl TimeInForce {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Gtc => "GTC",
            Self::Ioc => "IOC",
            Self::Fok => "FOK",
            Self::Day => "DAY",
        }
    }
}

/// Economic order intent key uniquely identified by exactly 6 fields.
///
/// Price, quantity, attempt number, and random UUIDs are deliberately excluded.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntentKey {
    pub round_id: String,
    pub account_id: String,
    pub strategy_run_id: String,
    pub instrument_id: String,
    pub side: OrderSide,
    pub leg_seq: u32,
}

impl IntentKey {
    /// Validates that all text identity fields are non-empty and free of control characters.
    pub fn validate(&self) -> Result<(), OrderGateError> {
        if !is_clean_text(&self.round_id) {
            return Err(OrderGateError::invalid_request("invalid_intent_round_id"));
        }
        if !is_clean_text(&self.account_id) {
            return Err(OrderGateError::invalid_request("invalid_intent_account_id"));
        }
        if !is_clean_text(&self.strategy_run_id) {
            return Err(OrderGateError::invalid_request(
                "invalid_intent_strategy_run_id",
            ));
        }
        if !is_clean_text(&self.instrument_id) {
            return Err(OrderGateError::invalid_request(
                "invalid_intent_instrument_id",
            ));
        }
        Ok(())
    }

    /// Derives a deterministic 32-character ASCII broker client order ID from the 6 intent fields.
    pub fn client_order_id(&self) -> String {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, "intent_v1");
        hash_field(&mut hasher, &self.round_id);
        hash_field(&mut hasher, &self.account_id);
        hash_field(&mut hasher, &self.strategy_run_id);
        hash_field(&mut hasher, &self.instrument_id);
        hash_field(&mut hasher, self.side.as_wire_str());
        hash_field(&mut hasher, &self.leg_seq.to_string());
        let digest = hasher.finalize();
        let prefix: Vec<u8> = digest.iter().take(15).copied().collect();
        format!("qb{}", hex::encode(prefix))
    }
}

/// Deterministic lowercase SHA-256 hex fingerprint of canonicalized order content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PayloadFingerprint(String);

impl PayloadFingerprint {
    /// Computes the canonical SHA-256 hex digest of an order request.
    pub fn compute(request: &OrderRequest) -> Result<Self, OrderGateError> {
        request.intent_key.validate()?;
        if request.scope.account_ref != request.intent_key.account_id {
            return Err(OrderGateError::invalid_request(
                "scope_intent_account_mismatch",
            ));
        }
        let (qty_dec, price_dec) = parse_order_decimals(request)?;
        let qty_norm = qty_dec.normalize().to_string();
        let price_norm = price_dec.normalize().to_string();

        let mut hasher = Sha256::new();
        hash_field(&mut hasher, "payload_v1");
        hash_field(&mut hasher, request.scope.venue.as_wire_str());
        hash_field(&mut hasher, request.scope.market.as_wire_str());
        hash_field(&mut hasher, request.scope.product.as_wire_str());
        hash_field(&mut hasher, request.scope.mode.as_wire_str());
        hash_field(&mut hasher, &request.intent_key.account_id);
        hash_field(&mut hasher, &request.intent_key.instrument_id);
        hash_field(&mut hasher, request.intent_key.side.as_wire_str());
        hash_field(&mut hasher, request.order_type.as_wire_str());
        hash_field(&mut hasher, &qty_norm);
        hash_field(&mut hasher, &price_norm);
        hash_field(&mut hasher, request.price.currency().as_str());
        hash_field(&mut hasher, request.time_in_force.as_wire_str());
        Ok(Self(hex::encode(hasher.finalize())))
    }

    /// Parses an existing 64-character lowercase SHA-256 hex fingerprint.
    pub fn parse_hex(value: impl Into<String>) -> Result<Self, OrderGateError> {
        let hex_str = value.into();
        let valid = hex_str.len() == 64
            && hex_str
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        if !valid {
            return Err(OrderGateError::invalid_request(
                "invalid_payload_fingerprint_hex",
            ));
        }
        Ok(Self(hex_str))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Complete order submission request bound to an economic `IntentKey` and `Scope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRequest {
    pub intent_key: IntentKey,
    pub scope: Scope,
    pub order_type: OrderType,
    pub quantity: Qty,
    pub price: Price,
    pub time_in_force: TimeInForce,
}

/// Operating policy snapshot checked immediately before write authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySnapshot {
    pub account_id: String,
    pub venue: Venue,
    pub market: Market,
    pub product: Product,
    pub mode: Mode,
    pub allow_orders: bool,
    pub dry_run: bool,
    pub revoked: bool,
    pub generation: u64,
    pub max_notional: Money,
    pub expires_at: UtcInstant,
}

/// Pre-confirmed approval record bound to `(IntentKey, PayloadFingerprint, generation)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRecord {
    pub intent_key: IntentKey,
    pub fingerprint: PayloadFingerprint,
    pub generation: u64,
    pub approval_ref: String,
    pub approved_at: UtcInstant,
}

/// Outcome recorded in the durable ledger for a single claimed dispatch attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    NotSent {
        reason: String,
        observed_at: UtcInstant,
    },
    Accepted {
        vendor_id: String,
        accepted_qty: Qty,
        observed_at: UtcInstant,
    },
    Rejected {
        reason: String,
        observed_at: UtcInstant,
    },
    Unknown {
        reason: String,
        observed_at: UtcInstant,
    },
}

impl AttemptOutcome {
    pub(crate) fn observed_at(&self) -> UtcInstant {
        match self {
            Self::NotSent { observed_at, .. }
            | Self::Accepted { observed_at, .. }
            | Self::Rejected { observed_at, .. }
            | Self::Unknown { observed_at, .. } => *observed_at,
        }
    }

    pub(crate) fn vendor_id(&self) -> Option<&str> {
        match self {
            Self::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            Self::NotSent { .. } | Self::Rejected { .. } | Self::Unknown { .. } => None,
        }
    }
}

/// Persisted lifecycle state of an economic order intent in the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerState {
    Sending,
    NotSent {
        reason: String,
        observed_at: UtcInstant,
    },
    Accepted {
        vendor_id: String,
        accepted_qty: Qty,
        observed_at: UtcInstant,
    },
    Rejected {
        reason: String,
        observed_at: UtcInstant,
    },
    Unknown {
        reason: String,
        observed_at: UtcInstant,
    },
}

/// Persisted ledger record for an economic order intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerRecord {
    pub intent_key: IntentKey,
    pub fingerprint: PayloadFingerprint,
    pub client_order_id: String,
    pub requested_qty: Qty,
    pub order_currency: Currency,
    pub generation: u64,
    pub attempt_id: u64,
    pub state: LedgerState,
    pub reconciled: Option<ReconcileSnapshot>,
}

/// Atomic pre-send claim request persisted before any broker wire call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRequest {
    pub intent_key: IntentKey,
    pub fingerprint: PayloadFingerprint,
    pub client_order_id: String,
    pub requested_qty: Qty,
    pub order_currency: Currency,
    pub generation: u64,
    pub claimed_at: UtcInstant,
}

/// Atomic outcome of `OrderLedgerPort::claim_sending`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimDecision {
    Claimed {
        attempt_id: u64,
    },
    AlreadyClaimed(Box<LedgerRecord>),
    Conflict {
        existing_fingerprint: PayloadFingerprint,
    },
    GenerationMismatch {
        expected: u64,
        actual: u64,
    },
}

/// Storage error returned by an `OrderLedgerPort` implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerError {
    pub reason: String,
}

impl LedgerError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "order ledger error: {}", self.reason)
    }
}

impl std::error::Error for LedgerError {}

/// Pure durable ledger port implemented by the host application (zero DB dependency in `quantus-connector`).
///
/// # Port Safety Contract
///
/// Implementations MUST enforce single-writer uniqueness on [`IntentKey`] inside an atomic
/// transaction:
/// - If a record already exists for `request.intent_key` with a **different** `fingerprint`,
///   [`Self::claim_sending`] MUST return [`ClaimDecision::Conflict`] without mutating state.
/// - If a record already exists for `request.intent_key` with the **same** `fingerprint`,
///   [`Self::claim_sending`] MUST return [`ClaimDecision::AlreadyClaimed`] regardless of its
///   current [`LedgerState`] — re-claiming is **strictly forbidden** for ALL existing states
///   (`Sending`, `Unknown`, `NotSent`, `Accepted`, and `Rejected`).
/// - If the account's persisted generation differs from `request.generation`,
///   [`Self::claim_sending`] MUST return [`ClaimDecision::GenerationMismatch`] without claiming.
/// - [`Self::record_outcome`] MUST verify `attempt_id` matches the claimed record.
/// - [`Self::save_reconcile`] MUST verify `record.intent_key.account_id == snapshot.account_id`
///   so cross-account reconciliation writes are impossible.
pub trait OrderLedgerPort: Send + Sync {
    /// Atomically claims `Sending` for `request.intent_key` only when no prior record exists.
    ///
    /// Existing records in `Sending`, `Unknown`, `NotSent`, `Accepted`, or `Rejected` MUST all
    /// return [`ClaimDecision::AlreadyClaimed`] (for matching fingerprint) or
    /// [`ClaimDecision::Conflict`] (for mismatched fingerprint), never [`ClaimDecision::Claimed`].
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a;

    /// Records the observed transport/broker outcome for a previously claimed attempt.
    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a;

    /// Loads the current persisted record for an economic intent key.
    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a;

    /// Lookup must succeed before inferring a match or absence from the daily list.
    fn nh_kr_linked_ids<'a>(
        &'a self,
        _key: &'a IntentKey,
        _observed: UtcInstant,
    ) -> impl Future<Output = Result<Vec<String>, LedgerError>> + Send + 'a {
        async { Err(LedgerError::new("nh_kr_links_unavailable")) }
    }

    fn nh_kr_confirmed_not_sent<'a>(
        &'a self,
        _key: &'a IntentKey,
        _fingerprint: &'a PayloadFingerprint,
    ) -> impl Future<Output = Result<bool, LedgerError>> + Send + 'a {
        async { Ok(false) }
    }

    fn resolve_nh_kr_not_sent<'a>(
        &'a self,
        _key: &'a IntentKey,
        _fingerprint: &'a PayloadFingerprint,
        _actor: &'a str,
        _evidence: &'a str,
        _now: UtcInstant,
    ) -> impl Future<Output = Result<(), LedgerError>> + Send + 'a {
        async { Err(LedgerError::new("nh_kr_resolution_unavailable")) }
    }

    /// NH KR found an unknown original order by its unique day-list entry.
    /// The durable ledger additionally appends proof of acceptance in this transaction.
    fn save_nh_kr_recovery<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
        _fingerprint: &'a PayloadFingerprint,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        self.save_reconcile(intent_key, snapshot)
    }

    /// Upbit additionally verified the echoed client identifier, market, side, price,
    /// quantity and persisted request fingerprint. Other stores retain ordinary behavior.
    fn save_verified_upbit_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        self.save_reconcile(intent_key, snapshot)
    }

    /// Hyperliquid verified an unknown intent via canonical CLOID, bound account, coin, side,
    /// and original size match. Durable stores record acceptance and resolve `reconciled_closed`
    /// in the same transaction when closed; other stores retain ordinary behavior.
    fn save_verified_hl_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
        _fingerprint: &'a PayloadFingerprint,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        self.save_reconcile(intent_key, snapshot)
    }

    /// Atomically reserves and durably persists the next strictly monotonic Hyperliquid signer
    /// millisecond nonce under `signer_scope_key` (`"hl-nonce:<env>:<signer>"`).
    fn reserve_hl_signer_nonce<'a>(
        &'a self,
        _signer_scope_key: &'a str,
        _candidate_ms: u64,
        _observed_at: UtcInstant,
    ) -> impl Future<Output = Result<u64, LedgerError>> + Send + 'a {
        async { Err(LedgerError::new("hl_durable_nonce_unsupported")) }
    }

    /// Saves a verified conservation-checked reconciliation snapshot for the intent's account only.
    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a;
}

pub use crate::order_wire::{OrderWireRequest, OrderWireResponse};

pub(crate) fn parse_order_decimals(
    request: &OrderRequest,
) -> Result<(Decimal, Decimal), OrderGateError> {
    let qty_text = request.quantity.value();
    let Some(qty) = parse_strict_decimal(&qty_text) else {
        return Err(OrderGateError::invalid_request("invalid_order_quantity"));
    };
    if qty <= Decimal::ZERO {
        return Err(OrderGateError::invalid_request(
            "non_positive_order_quantity",
        ));
    }
    let price_text = request.price.amount();
    let Some(price) = parse_strict_decimal(&price_text) else {
        return Err(OrderGateError::invalid_request("invalid_order_price"));
    };
    if price <= Decimal::ZERO {
        return Err(OrderGateError::invalid_request("non_positive_order_price"));
    }
    Ok((qty, price))
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
