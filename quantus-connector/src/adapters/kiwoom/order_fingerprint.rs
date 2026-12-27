//! Deterministic SHA-256 payload fingerprints and economic pre-validation for Kiwoom orders & cancels.
use qb_types::{Currency, Price};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::kiwoom::{
        env::{resolve_us_venue, KiwoomUsVenue},
        errors::KiwoomOrderError,
        order::{KiwoomCancelOrderRequest, KiwoomNewOrderRequest},
        parse::{
            currency_for_market, is_valid_market_order_no, normalize_input_symbol,
            parse_positive_whole_qty,
        },
        types::KiwoomOrderType,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

const CANONICAL_PROFILE_TAG: &str = "canonical_rest";

pub(crate) struct ValidatedOrderEconomics {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) price: Price,
    pub(crate) price_wire: String,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) us_venue: Option<KiwoomUsVenue>,
}

/// Validates limit-only, positive whole quantity, market price/currency rules, and computes exact notional.
pub(crate) fn validate_order_economics(
    scope: &Scope,
    request: &KiwoomNewOrderRequest,
    configured_us_venue: Option<KiwoomUsVenue>,
) -> Result<ValidatedOrderEconomics, KiwoomOrderError> {
    if request.order_type != KiwoomOrderType::Limit {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_limit_orders_only",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kiwoom_invalid_order_qty")
        .map_err(KiwoomOrderError::pre_send_rejected)?;
    let Some(price) = &request.price else {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_limit_price_required",
        ));
    };
    let expected_ccy =
        currency_for_market(scope.market).map_err(KiwoomOrderError::pre_send_rejected)?;
    if price.currency() != &expected_ccy {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_price_currency_mismatch",
        ));
    }
    let price_dec = parse_strict_decimal(&price.amount())
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_order_price"))?;

    let (price_wire, us_venue) = match scope.market {
        Market::Kr => {
            if !price_dec.fract().is_zero() {
                return Err(KiwoomOrderError::pre_send_rejected(
                    "kiwoom_kr_price_must_be_whole_won",
                ));
            }
            let whole_won = u64::try_from(price_dec)
                .map_err(|_| KiwoomOrderError::pre_send_rejected("kiwoom_kr_price_overflow"))?;
            (whole_won.to_string(), None)
        }
        Market::Us => {
            let venue = resolve_us_venue(configured_us_venue, request.us_venue)?;
            (price_dec.normalize().to_string(), Some(venue))
        }
        Market::Crypto => {
            return Err(KiwoomOrderError::pre_send_rejected("unsupported_market"));
        }
    };

    let notional = Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_order_notional_overflow"))?;

    Ok(ValidatedOrderEconomics {
        norm_symbol,
        qty_u64,
        price: price.clone(),
        price_wire,
        notional,
        currency: expected_ccy,
        us_venue,
    })
}

/// Computes the deterministic SHA-256 payload fingerprint binding every economic field of a Kiwoom order.
pub fn kiwoom_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KiwoomNewOrderRequest,
) -> Result<PayloadFingerprint, KiwoomOrderError> {
    intent_key
        .validate()
        .map_err(KiwoomOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KiwoomOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kiwoom_invalid_order_qty")
        .map_err(KiwoomOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = match &request.price {
        Some(price) => {
            let dec = parse_strict_decimal(&price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_order_price"))?;
            (dec.normalize().to_string(), price.currency().as_str())
        }
        None => ("NONE".to_owned(), ""),
    };
    let venue_tag = match scope.market {
        Market::Kr => "KRX",
        Market::Us => request.us_venue.map_or("NONE", KiwoomUsVenue::as_stex_tp),
        Market::Crypto => return Err(KiwoomOrderError::pre_send_rejected("unsupported_market")),
    };

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kiwoom_order_v1");
    hash_field(&mut hasher, CANONICAL_PROFILE_TAG);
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
        .map_err(KiwoomOrderError::from_gate_error)
}

/// Computes the deterministic SHA-256 payload fingerprint binding every economic field of a Kiwoom cancel.
pub fn kiwoom_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &KiwoomCancelOrderRequest,
) -> Result<PayloadFingerprint, KiwoomOrderError> {
    intent_key
        .validate()
        .map_err(KiwoomOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(KiwoomOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(KiwoomOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_valid_market_order_no(scope.market, &request.order_id) {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_invalid_order_no",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kiwoom_invalid_cancel_qty")
        .map_err(KiwoomOrderError::pre_send_rejected)?;
    let venue_tag = match scope.market {
        Market::Kr => "KRX",
        Market::Us => request.us_venue.map_or("NONE", KiwoomUsVenue::as_stex_tp),
        Market::Crypto => return Err(KiwoomOrderError::pre_send_rejected("unsupported_market")),
    };

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "kiwoom_cancel_v1");
    hash_field(&mut hasher, CANONICAL_PROFILE_TAG);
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
    hash_field(&mut hasher, &request.order_id);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(KiwoomOrderError::from_gate_error)
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
