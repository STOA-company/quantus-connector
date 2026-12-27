//! Deterministic SHA-256 payload fingerprints for LS KR/US orders and single-order cancels.
use qb_types::Price;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::ls::{
        env::LsUsVenue,
        errors::LsOrderError,
        order::{LsCancelOrderRequest, LsNewOrderRequest},
        parse::{
            canonical_ls_order_id, is_valid_yyyymmdd, normalize_input_symbol,
            parse_positive_whole_qty,
        },
        types::LsOrderType,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

/// Computes the deterministic lowercase SHA-256 fingerprint binding every economic field of an LS
/// KR/US new order request (including `market_reference_price` for KR `Market` and `ord_dt` for US).
pub fn ls_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &LsNewOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<PayloadFingerprint, LsOrderError> {
    intent_key
        .validate()
        .map_err(LsOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(LsOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "ls_invalid_order_qty")
        .map_err(LsOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = match &request.price {
        Some(price) => {
            let dec = parse_strict_decimal(&price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_order_price"))?;
            (dec.normalize().to_string(), price.currency().as_str())
        }
        None => ("NONE".to_owned(), ""),
    };
    let (ref_norm, ref_ccy) = match (request.order_type, market_reference_price) {
        (LsOrderType::Limit, Some(_)) => {
            return Err(LsOrderError::pre_send_rejected(
                "ls_limit_order_forbids_reference_price",
            ));
        }
        (LsOrderType::Limit, None) => ("NONE".to_owned(), ""),
        (LsOrderType::Market, None) => {
            return Err(LsOrderError::policy_rejected(
                "ls_market_reference_price_required",
            ));
        }
        (LsOrderType::Market, Some(ref_price)) => {
            let dec = parse_strict_decimal(&ref_price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| {
                    LsOrderError::policy_rejected("ls_invalid_market_reference_price")
                })?;
            (dec.normalize().to_string(), ref_price.currency().as_str())
        }
    };
    let venue_tag = venue_fingerprint_tag(scope.market, request.us_venue)?;
    let ord_dt_tag = ord_dt_fingerprint_tag(scope.market, request.ord_dt.as_deref())?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "ls_order_v1");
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
    hash_field(&mut hasher, &ref_norm);
    hash_field(&mut hasher, ref_ccy);
    hash_field(&mut hasher, venue_tag);
    hash_field(&mut hasher, ord_dt_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(LsOrderError::from_gate_error)
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every field of an LS cancel.
/// Canonicalizes `order_id` (`"0008901"` == `"8901"`) so leading zeros never split intent identity.
pub fn ls_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &LsCancelOrderRequest,
) -> Result<PayloadFingerprint, LsOrderError> {
    intent_key
        .validate()
        .map_err(LsOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(LsOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(LsOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let canonical_id = canonical_ls_order_id(&request.order_id)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "ls_invalid_cancel_qty")
        .map_err(LsOrderError::pre_send_rejected)?;
    let venue_tag = venue_fingerprint_tag(scope.market, request.us_venue)?;
    let ord_dt_tag = ord_dt_fingerprint_tag(scope.market, request.ord_dt.as_deref())?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "ls_cancel_v1");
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
    hash_field(&mut hasher, &canonical_id);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, venue_tag);
    hash_field(&mut hasher, ord_dt_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(LsOrderError::from_gate_error)
}

fn venue_fingerprint_tag(
    market: Market,
    us_venue: Option<LsUsVenue>,
) -> Result<&'static str, LsOrderError> {
    match market {
        Market::Kr => Ok("KRX"),
        Market::Us => us_venue
            .map(LsUsVenue::as_venue_code)
            .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required")),
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn ord_dt_fingerprint_tag(market: Market, ord_dt: Option<&str>) -> Result<&str, LsOrderError> {
    match market {
        Market::Kr => Ok(ord_dt.unwrap_or("")),
        Market::Us => {
            let dt = ord_dt
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_explicit_ord_dt_required"))?;
            if !is_valid_yyyymmdd(dt) {
                return Err(LsOrderError::pre_send_rejected("invalid_ls_order_date"));
            }
            Ok(dt)
        }
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
