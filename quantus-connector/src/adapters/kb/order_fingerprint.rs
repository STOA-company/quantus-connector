//! Canonical SHA-256 payload fingerprinting and pre-send economic validation for KB writes.
use qb_types::{Currency, Price};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::kb::{
        env::{is_valid_kb_order_no, normalize_kb_symbol, resolve_kb_us_venue, KbUsVenue},
        errors::KbOrderError,
        order::{KbCancelOrderRequest, KbNewOrderRequest, KbOrderType},
        parse::{currency_for_kb_market, parse_positive_whole_qty},
        wire_limits::{format_kb_limit_price, format_kb_whole_qty},
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

pub(crate) struct ValidatedKbOrderEconomics {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) qty_wire: String,
    pub(crate) price: Price,
    pub(crate) price_wire: String,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) us_venue: Option<KbUsVenue>,
}

pub(crate) struct ValidatedKbCancelBasics {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) qty_wire: String,
    pub(crate) currency: Currency,
    pub(crate) us_venue: Option<KbUsVenue>,
}

/// Validates order economics, limit-only constraint, XLSX precision/length, and US venue binding.
pub(crate) fn validate_kb_order_economics(
    scope: &Scope,
    request: &KbNewOrderRequest,
    configured_us_venue: Option<KbUsVenue>,
) -> Result<ValidatedKbOrderEconomics, KbOrderError> {
    if request.order_type != KbOrderType::Limit {
        return Err(KbOrderError::pre_send_rejected(
            "kb_market_order_not_supported",
        ));
    }
    let norm_symbol = normalize_kb_symbol(scope.market, &request.symbol)
        .ok_or_else(|| KbOrderError::pre_send_rejected("kb_invalid_symbol"))?;
    let currency = currency_for_kb_market(scope.market).map_err(KbOrderError::pre_send_rejected)?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kb_invalid_order_quantity")
        .map_err(KbOrderError::pre_send_rejected)?;
    let qty_wire = format_kb_whole_qty(qty_u64, scope.market)?;
    let Some(price) = request.price.clone() else {
        return Err(KbOrderError::pre_send_rejected(
            "kb_limit_order_requires_price",
        ));
    };
    if price.currency() != &currency {
        return Err(KbOrderError::pre_send_rejected(
            "kb_order_currency_mismatch",
        ));
    }
    let Some(price_dec) = parse_strict_decimal(&price.amount()) else {
        return Err(KbOrderError::pre_send_rejected("kb_invalid_order_price"));
    };
    let price_wire = format_kb_limit_price(price_dec, scope.market)?;
    let notional = Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| KbOrderError::pre_send_rejected("kb_order_notional_overflow"))?;
    let us_venue = match scope.market {
        Market::Kr => {
            if request.us_venue.is_some() {
                return Err(KbOrderError::pre_send_rejected(
                    "kb_kr_order_forbids_us_venue",
                ));
            }
            None
        }
        Market::Us => Some(resolve_kb_us_venue(configured_us_venue, request.us_venue)?),
        Market::Crypto => {
            return Err(KbOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    Ok(ValidatedKbOrderEconomics {
        norm_symbol,
        qty_u64,
        qty_wire,
        price,
        price_wire,
        notional,
        currency,
        us_venue,
    })
}

/// Validates cancel input structure, verbatim order number, positive whole qty, and US venue.
pub(crate) fn validate_kb_cancel_basics(
    scope: &Scope,
    request: &KbCancelOrderRequest,
    configured_us_venue: Option<KbUsVenue>,
) -> Result<ValidatedKbCancelBasics, KbOrderError> {
    if !is_valid_kb_order_no(&request.order_id) {
        return Err(KbOrderError::pre_send_rejected("kb_invalid_order_no"));
    }
    let norm_symbol = normalize_kb_symbol(scope.market, &request.symbol)
        .ok_or_else(|| KbOrderError::pre_send_rejected("kb_invalid_symbol"))?;
    let currency = currency_for_kb_market(scope.market).map_err(KbOrderError::pre_send_rejected)?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kb_invalid_cancel_quantity")
        .map_err(KbOrderError::pre_send_rejected)?;
    let qty_wire = format_kb_whole_qty(qty_u64, scope.market)?;
    let us_venue = match scope.market {
        Market::Kr => {
            if request.us_venue.is_some() {
                return Err(KbOrderError::pre_send_rejected(
                    "kb_kr_cancel_forbids_us_venue",
                ));
            }
            None
        }
        Market::Us => Some(resolve_kb_us_venue(configured_us_venue, request.us_venue)?),
        Market::Crypto => {
            return Err(KbOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    request
        .original_intent_key
        .validate()
        .map_err(KbOrderError::from_gate_error)?;
    Ok(ValidatedKbCancelBasics {
        norm_symbol,
        qty_u64,
        qty_wire,
        currency,
        us_venue,
    })
}

/// Computes the deterministic SHA-256 fingerprint for a KB new order request.
pub fn kb_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KbNewOrderRequest,
    configured_us_venue: Option<KbUsVenue>,
) -> Result<PayloadFingerprint, KbOrderError> {
    intent_key
        .validate()
        .map_err(KbOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KbOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let econ = validate_kb_order_economics(scope, request, configured_us_venue)?;
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kb_order_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &econ.norm_symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &econ.qty_wire);
    hash_field(&mut hasher, &econ.price_wire);
    hash_field(&mut hasher, econ.currency.as_str());
    hash_field(
        &mut hasher,
        econ.us_venue.map(KbUsVenue::as_kb_code).unwrap_or("KRX"),
    );
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(KbOrderError::from_gate_error)
}

/// Computes the deterministic SHA-256 fingerprint for a KB single-order cancel request.
pub fn kb_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KbCancelOrderRequest,
    configured_us_venue: Option<KbUsVenue>,
) -> Result<PayloadFingerprint, KbOrderError> {
    intent_key
        .validate()
        .map_err(KbOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KbOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let basics = validate_kb_cancel_basics(scope, request, configured_us_venue)?;
    let orig = &request.original_intent_key;
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kb_cancel_v1");
    hash_field(&mut hasher, scope.venue.as_wire_str());
    hash_field(&mut hasher, scope.market.as_wire_str());
    hash_field(&mut hasher, scope.product.as_wire_str());
    hash_field(&mut hasher, scope.mode.as_wire_str());
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &basics.norm_symbol);
    hash_field(&mut hasher, &request.order_id);
    hash_field(&mut hasher, &basics.qty_wire);
    hash_field(&mut hasher, basics.currency.as_str());
    hash_field(
        &mut hasher,
        basics.us_venue.map(KbUsVenue::as_kb_code).unwrap_or("KRX"),
    );
    hash_field(&mut hasher, &orig.round_id);
    hash_field(&mut hasher, &orig.account_id);
    hash_field(&mut hasher, &orig.strategy_run_id);
    hash_field(&mut hasher, &orig.instrument_id);
    hash_field(&mut hasher, orig.side.as_wire_str());
    hash_field(&mut hasher, &orig.leg_seq.to_string());
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(KbOrderError::from_gate_error)
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
