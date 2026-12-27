//! Deterministic SHA-256 payload fingerprints for DBFI KR/US orders and single-order cancels.
use qb_types::Price;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::dbfi::{
        env::{DbfiKrVenue, DbfiUsVenue},
        errors::DbfiOrderError,
        order::{DbfiCancelOrderRequest, DbfiNewOrderRequest},
        read_parse::{
            normalize_input_symbol, parse_positive_order_no_str, parse_positive_whole_qty,
        },
        types::DbfiOrderType,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

/// Computes the deterministic lowercase SHA-256 fingerprint binding every economic field
/// of a DBFI KR/US new order request (including `market_reference_price` for `Market`/`Close`).
pub fn dbfi_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &DbfiNewOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<PayloadFingerprint, DbfiOrderError> {
    intent_key
        .validate()
        .map_err(DbfiOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(DbfiOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "dbfi_invalid_order_qty")
        .map_err(DbfiOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = match &request.price {
        Some(price) => {
            let dec = parse_strict_decimal(&price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_order_price"))?;
            (dec.normalize().to_string(), price.currency().as_str())
        }
        None => ("NONE".to_owned(), ""),
    };
    let (ref_norm, ref_ccy) = match (request.order_type, market_reference_price) {
        (DbfiOrderType::Limit, Some(_)) => {
            return Err(DbfiOrderError::pre_send_rejected(
                "dbfi_limit_order_forbids_reference_price",
            ));
        }
        (DbfiOrderType::Limit, None) => ("NONE".to_owned(), ""),
        (DbfiOrderType::Market | DbfiOrderType::Close, None) => {
            return Err(DbfiOrderError::policy_rejected(
                "dbfi_market_reference_price_required",
            ));
        }
        (DbfiOrderType::Market | DbfiOrderType::Close, Some(ref_price)) => {
            let dec = parse_strict_decimal(&ref_price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| {
                    DbfiOrderError::policy_rejected("dbfi_invalid_market_reference_price")
                })?;
            (dec.normalize().to_string(), ref_price.currency().as_str())
        }
    };
    let venue_tag = venue_fingerprint_tag(scope.market, request.kr_venue, request.us_venue)?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "dbfi_order_v1");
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
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(DbfiOrderError::from_gate_error)
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every field of a DBFI cancel.
pub fn dbfi_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &DbfiCancelOrderRequest,
) -> Result<PayloadFingerprint, DbfiOrderError> {
    intent_key
        .validate()
        .map_err(DbfiOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(DbfiOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(DbfiOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let ord_no = parse_positive_order_no_str(&request.order_id)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "dbfi_invalid_cancel_qty")
        .map_err(DbfiOrderError::pre_send_rejected)?;
    let venue_tag = venue_fingerprint_tag(scope.market, request.kr_venue, request.us_venue)?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "dbfi_cancel_v1");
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
    hash_field(&mut hasher, &ord_no.to_string());
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(DbfiOrderError::from_gate_error)
}

fn venue_fingerprint_tag(
    market: Market,
    kr_venue: Option<DbfiKrVenue>,
    us_venue: Option<DbfiUsVenue>,
) -> Result<&'static str, DbfiOrderError> {
    match market {
        Market::Kr => Ok(kr_venue.unwrap_or(DbfiKrVenue::Krx).as_venue_code()),
        Market::Us => Ok(us_venue.map_or("NONE", DbfiUsVenue::as_venue_code)),
        Market::Crypto => Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
