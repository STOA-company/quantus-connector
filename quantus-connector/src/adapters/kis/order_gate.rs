//! Two-stage write gate types, deterministic fingerprints, atomic ledger claim, and dispatch helpers.
use std::fmt;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Price, Qty,
};
use sha2::{Digest, Sha256};

use crate::{
    adapters::kis::{
        cancel::KisCancelRequest,
        orders::{KisOrderRequest, PreparedPost},
        wire::{KisHttpResponse, KisTransport},
        write_policy::{
            hash_field, kis_order_type_wire, parse_market_reference_price, parse_positive_decimal,
        },
        KisOrderType, KisUsVenue,
    },
    core::{ConfirmedIntent, ConnectorError, Mode, Scope, Venue, WritePermit},
    order::{
        ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord,
        OrderLedgerPort, PayloadFingerprint, PolicySnapshot,
    },
    order_gate::{OrderGateError, PayloadConflict},
};

/// Guard bundle binding policy, approval, economic intent, scope, and market-order reference price.
#[derive(Debug, Clone, Copy)]
pub struct KisWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
    pub market_reference_price: Option<&'a Price>,
}

/// Outcome returned by guarded KIS single-POST write operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KisWriteOutcome<T> {
    /// Atomic `claim_sending` succeeded and at most one `NoRetry::send` POST was attempted.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: Observed<T>,
        record: Option<Box<LedgerRecord>>,
    },
    /// Economic `IntentKey` was already recorded with the same fingerprint; 0 POSTs dispatched.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Explicit rejection or failure returned by guarded KIS write operations (0 POSTs dispatched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KisWriteError {
    InvalidConfig { reason: String },
    Unsupported { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl KisWriteError {
    pub(crate) fn invalid_config(reason: impl Into<String>) -> Self {
        Self::InvalidConfig {
            reason: reason.into(),
        }
    }

    pub(crate) fn unsupported(reason: impl Into<String>) -> Self {
        Self::Unsupported {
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

    pub(crate) fn ledger_unavailable(reason: impl Into<String>) -> Self {
        Self::LedgerUnavailable {
            reason: reason.into(),
        }
    }

    pub(crate) fn from_gate_error(error: OrderGateError) -> Self {
        match error {
            OrderGateError::InvalidConfig { reason }
            | OrderGateError::InvalidRequest { reason } => Self::InvalidConfig { reason },
            OrderGateError::PolicyRejected { reason } => Self::PolicyRejected { reason },
            OrderGateError::ApprovalRejected { reason } => Self::ApprovalRejected { reason },
            OrderGateError::Conflict(conflict) => Self::Conflict(conflict),
            OrderGateError::LedgerUnavailable { reason } => Self::LedgerUnavailable { reason },
            OrderGateError::ClockFailure => Self::ClockFailure,
        }
    }
}

impl From<ConnectorError> for KisWriteError {
    fn from(error: ConnectorError) -> Self {
        match error {
            ConnectorError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            ConnectorError::Unsupported { reason } => Self::Unsupported { reason },
            ConnectorError::ClockFailure => Self::ClockFailure,
            ConnectorError::WriteDisabled { reason } => Self::PolicyRejected { reason },
        }
    }
}

impl fmt::Display for KisWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid kis write config: {reason}"),
            Self::Unsupported { reason } => write!(f, "unsupported kis write operation: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "kis write policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "kis write approval rejected: {reason}"),
            Self::Conflict(conflict) => write!(
                f,
                "kis payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => {
                write!(f, "kis write ledger unavailable: {reason}")
            }
            Self::ClockFailure => f.write_str("kis write clock unavailable"),
        }
    }
}

impl std::error::Error for KisWriteError {}

/// Computes the deterministic lowercase SHA-256 fingerprint for a KIS order placement request.
pub fn kis_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KisOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<PayloadFingerprint, KisWriteError> {
    intent_key
        .validate()
        .map_err(KisWriteError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KisWriteError::invalid_config(
            "scope_intent_account_mismatch",
        ));
    }
    let qty_dec = parse_positive_decimal(&request.quantity.value(), "kis_invalid_order_qty")?;
    let (price_norm, price_ccy) = match &request.price {
        Some(price) => {
            let dec = parse_positive_decimal(&price.amount(), "kis_invalid_order_price")?;
            (dec.normalize().to_string(), price.currency().as_str())
        }
        None => ("NONE".to_owned(), ""),
    };
    let (ref_price_norm, ref_price_ccy) = match (request.order_type, market_reference_price) {
        (KisOrderType::Limit, Some(_)) => {
            return Err(KisWriteError::invalid_config(
                "kis_limit_order_forbids_reference_price",
            ));
        }
        (KisOrderType::Limit, None) => ("NONE".to_owned(), ""),
        (KisOrderType::Market | KisOrderType::AfterHoursClose, None) => {
            return Err(KisWriteError::policy_rejected(
                "kis_market_reference_price_required",
            ));
        }
        (KisOrderType::Market | KisOrderType::AfterHoursClose, Some(ref_price)) => {
            let dec = parse_market_reference_price(ref_price)?;
            (dec.normalize().to_string(), ref_price.currency().as_str())
        }
    };
    let venue_tag = request
        .us_venue
        .map_or("NONE", KisUsVenue::as_order_excg_cd);

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kis_order_v2");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &intent_key.instrument_id);
    hash_field(&mut hasher, intent_key.side.as_wire_str());
    hash_field(&mut hasher, &request.symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, kis_order_type_wire(request.order_type));
    hash_field(&mut hasher, &qty_dec.normalize().to_string());
    hash_field(&mut hasher, &price_norm);
    hash_field(&mut hasher, price_ccy);
    hash_field(&mut hasher, &ref_price_norm);
    hash_field(&mut hasher, ref_price_ccy);
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(KisWriteError::from_gate_error)
}

/// Computes the deterministic lowercase SHA-256 fingerprint for a KIS cancel request.
pub fn kis_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KisCancelRequest,
) -> Result<PayloadFingerprint, KisWriteError> {
    intent_key
        .validate()
        .map_err(KisWriteError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KisWriteError::invalid_config(
            "scope_intent_account_mismatch",
        ));
    }
    let qty_dec = parse_positive_decimal(&request.quantity.value(), "kis_invalid_order_qty")?;
    let trade_date = request.trade_date.as_deref().unwrap_or("");
    let venue_tag = request
        .us_venue
        .map_or("NONE", KisUsVenue::as_order_excg_cd);

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kis_cancel_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &intent_key.instrument_id);
    hash_field(&mut hasher, intent_key.side.as_wire_str());
    hash_field(&mut hasher, &request.order_id);
    hash_field(&mut hasher, &request.symbol);
    hash_field(&mut hasher, &qty_dec.normalize().to_string());
    hash_field(&mut hasher, trade_date);
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(KisWriteError::from_gate_error)
}

/// Sealed pre-claim authorization bundle uniting verified `WritePermit` and `ConfirmedIntent`.
pub(crate) struct KisAuthorizedWrite {
    pub(crate) permit: WritePermit,
    pub(crate) confirmed: ConfirmedIntent,
    pub(crate) fingerprint: PayloadFingerprint,
    pub(crate) order_currency: Currency,
    pub(crate) now: UtcInstant,
}

/// Move-only post-claim grant consumed at single-POST dispatch and ledger outcome recording.
pub(crate) struct KisDispatchGrant {
    permit: WritePermit,
    confirmed: ConfirmedIntent,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) enum KisClaimSlot {
    Acquired(Box<KisDispatchGrant>),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn check_existing_kis_write<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    auth: &KisAuthorizedWrite,
) -> Result<Option<Box<LedgerRecord>>, KisWriteError> {
    match ledger.load_record(&auth.confirmed.intent_key).await {
        Ok(Some(existing)) => {
            if existing.fingerprint == auth.fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(KisWriteError::Conflict(Box::new(PayloadConflict {
                    intent_key: auth.confirmed.intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: auth.fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(error) => Err(KisWriteError::ledger_unavailable(error.reason)),
    }
}

pub(crate) async fn claim_kis_write<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    auth: KisAuthorizedWrite,
    requested_qty: &Qty,
) -> Result<KisClaimSlot, KisWriteError> {
    let client_order_id = auth.confirmed.intent_key.client_order_id();
    let claim = ClaimRequest {
        intent_key: auth.confirmed.intent_key.clone(),
        fingerprint: auth.fingerprint.clone(),
        client_order_id: client_order_id.clone(),
        requested_qty: requested_qty.clone(),
        order_currency: auth.order_currency,
        generation: auth.permit.generation,
        claimed_at: auth.now,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => {
            Ok(KisClaimSlot::Acquired(Box::new(KisDispatchGrant {
                permit: auth.permit,
                confirmed: auth.confirmed,
                attempt_id,
                client_order_id,
                claimed_at: auth.now,
            })))
        }
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(KisClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(KisWriteError::Conflict(Box::new(PayloadConflict {
            intent_key: auth.confirmed.intent_key,
            existing_fingerprint,
            requested_fingerprint: auth.fingerprint,
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(KisWriteError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(error) => Err(KisWriteError::ledger_unavailable(error.reason)),
    }
}

pub(crate) async fn send_authorized_post(
    transport: &KisTransport,
    grant: &KisDispatchGrant,
    prepared: PreparedPost,
    deadline: Deadline,
) -> Result<KisHttpResponse, String> {
    if grant.permit.venue != Venue::Kis || grant.permit.mode == Mode::Live {
        return Err("kis_invalid_dispatch_permit".to_owned());
    }
    if grant.permit.account_id != grant.confirmed.intent_key.account_id
        || grant.permit.generation != grant.confirmed.generation
    {
        return Err("kis_invalid_dispatch_binding".to_owned());
    }
    transport
        .send_post(prepared.path, prepared.tr_id, prepared.body, deadline)
        .await
}

pub(crate) async fn record_kis_dispatch<L, C, T>(
    ledger: &L,
    grant: KisDispatchGrant,
    outcome: Observed<T>,
    accepted: Option<(String, Qty, UtcInstant)>,
    clock: &C,
) -> KisWriteOutcome<T>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let attempt_outcome = match (&outcome, accepted) {
        (Observed::Known(_), Some((vendor_id, accepted_qty, observed_at))) => {
            AttemptOutcome::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            }
        }
        (Observed::Unknown { reason }, _) => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at: clock.now().unwrap_or(grant.claimed_at),
        },
        (Observed::Known(_), None) => AttemptOutcome::Unknown {
            reason: "kis_missing_accepted_metadata".to_owned(),
            observed_at: clock.now().unwrap_or(grant.claimed_at),
        },
    };
    let record = ledger
        .record_outcome(
            &grant.confirmed.intent_key,
            grant.attempt_id,
            &attempt_outcome,
        )
        .await
        .ok()
        .map(Box::new);
    KisWriteOutcome::Dispatched {
        attempt_id: grant.attempt_id,
        client_order_id: grant.client_order_id,
        outcome,
        record,
    }
}
