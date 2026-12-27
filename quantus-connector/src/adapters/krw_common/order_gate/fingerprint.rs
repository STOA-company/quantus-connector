use sha2::{Digest, Sha256};

use super::{resolve_client_order_id, validate_guard_identity_parts};
use crate::{
    adapters::krw_common::{
        idempotency::{
            is_valid_exchange_order_id, parse_canonical_spot_symbol, validate_client_order_id,
        },
        order::{KrwCancelOrderRequest, KrwNewOrderRequest, KrwOrderError},
        KrwScope,
    },
    order::{IntentKey, PayloadFingerprint},
};

/// Computes the canonical lowercase SHA-256 hex [`PayloadFingerprint`] for a new KRW order.
pub fn krw_order_fingerprint(
    scope: &KrwScope,
    intent_key: &IntentKey,
    request: &KrwNewOrderRequest,
) -> Result<PayloadFingerprint, KrwOrderError> {
    validate_guard_identity_parts(scope, intent_key)?;
    let symbol =
        parse_canonical_spot_symbol(&request.symbol).map_err(KrwOrderError::pre_send_rejected)?;
    if intent_key.instrument_id != symbol.canonical {
        return Err(KrwOrderError::pre_send_rejected("intent_symbol_mismatch"));
    }
    if intent_key.side != request.side {
        return Err(KrwOrderError::pre_send_rejected("intent_side_mismatch"));
    }
    let cid = resolve_client_order_id(scope.venue, intent_key, request.client_order_id.as_deref())?;
    let price_str = request
        .price
        .map(|p| p.normalize().to_string())
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "krw_order_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &symbol.canonical);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &request.quantity.normalize().to_string());
    hash_field(&mut hasher, &price_str);
    hash_field(&mut hasher, &cid);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(|err| KrwOrderError::pre_send_rejected(err.to_string()))
}

/// Computes the canonical lowercase SHA-256 hex [`PayloadFingerprint`] for a KRW cancel request.
pub fn krw_cancel_fingerprint(
    scope: &KrwScope,
    intent_key: &IntentKey,
    request: &KrwCancelOrderRequest,
) -> Result<PayloadFingerprint, KrwOrderError> {
    validate_guard_identity_parts(scope, intent_key)?;
    request
        .original_intent_key
        .validate()
        .map_err(|_| KrwOrderError::pre_send_rejected("invalid_original_intent_key"))?;
    let symbol =
        parse_canonical_spot_symbol(&request.symbol).map_err(KrwOrderError::pre_send_rejected)?;
    if !is_valid_exchange_order_id(&request.order_id) {
        return Err(KrwOrderError::pre_send_rejected("invalid_cancel_order_id"));
    }
    if let Some(cid) = request.client_order_id.as_deref() {
        validate_client_order_id(scope.venue, cid).map_err(KrwOrderError::pre_send_rejected)?;
    }
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "krw_cancel_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &symbol.canonical);
    hash_field(&mut hasher, &request.original_intent_key.round_id);
    hash_field(
        &mut hasher,
        &request.original_intent_key.leg_seq.to_string(),
    );
    hash_field(&mut hasher, &request.order_id);
    hash_field(
        &mut hasher,
        request.client_order_id.as_deref().unwrap_or(""),
    );
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(|err| KrwOrderError::pre_send_rejected(err.to_string()))
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(value.as_bytes());
}
