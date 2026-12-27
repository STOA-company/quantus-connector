//! Deterministic SHA-256 payload fingerprints for NH KR/US cash limit orders and cancels.
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::nh::{
        env::NhKrVenue,
        errors::NhOrderError,
        order::{NhCancelOrderRequest, NhNewOrderRequest},
        order_parse::{parse_positive_whole_qty, parse_prefixed_order_id},
        read_parse::normalize_input_symbol,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

/// Canonical effective KR venue bound into the order approval fingerprint (`None` defaults to `KRX`).
pub(crate) fn effective_kr_venue(request_venue: Option<NhKrVenue>) -> NhKrVenue {
    request_venue.unwrap_or(NhKrVenue::Krx)
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every economic field of an NH order.
pub fn nh_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &NhNewOrderRequest,
) -> Result<PayloadFingerprint, NhOrderError> {
    intent_key
        .validate()
        .map_err(NhOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(NhOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "nh_invalid_order_qty")
        .map_err(NhOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = match &request.price {
        Some(price) => {
            let dec = parse_strict_decimal(&price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_order_price"))?;
            (dec.normalize().to_string(), price.currency().as_str())
        }
        None => ("NONE".to_owned(), ""),
    };
    let venue_tag = match scope.market {
        Market::Kr => effective_kr_venue(request.kr_venue).as_wire_str(),
        Market::Us => "US",
        Market::Crypto => return Err(NhOrderError::pre_send_rejected("unsupported_market")),
    };

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "nh_order_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &intent_key.instrument_id);
    hash_field(&mut hasher, intent_key.side.as_wire_str());
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, &price_norm);
    hash_field(&mut hasher, price_ccy);
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(NhOrderError::from_gate_error)
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every field of an NH cancel.
pub fn nh_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &NhCancelOrderRequest,
) -> Result<PayloadFingerprint, NhOrderError> {
    intent_key
        .validate()
        .map_err(NhOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(NhOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(NhOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let (exact_order_id, _) = parse_prefixed_order_id(scope.market, &request.order_id)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_cancel_order_id"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "nh_invalid_cancel_qty")
        .map_err(NhOrderError::pre_send_rejected)?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "nh_cancel_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &intent_key.instrument_id);
    hash_field(&mut hasher, intent_key.side.as_wire_str());
    hash_field(&mut hasher, &request.original_intent_key.round_id);
    hash_field(&mut hasher, &request.original_intent_key.account_id);
    hash_field(&mut hasher, &request.original_intent_key.strategy_run_id);
    hash_field(&mut hasher, &request.original_intent_key.instrument_id);
    hash_field(&mut hasher, request.original_intent_key.side.as_wire_str());
    hash_field(
        &mut hasher,
        &request.original_intent_key.leg_seq.to_string(),
    );
    hash_field(&mut hasher, &exact_order_id);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, &qty_u64.to_string());
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(NhOrderError::from_gate_error)
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
