//! Deterministic SHA-256 payload fingerprints, double write locks, and economic validators.
use qb_types::{Currency, Price, Qty};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::meritz::{
        env::{resolve_us_venue, MeritzUsVenue},
        http::MeritzTransport,
        order::{MeritzCancelOrderRequest, MeritzModifyOrderRequest, MeritzNewOrderRequest},
        parse::{
            currency_for_market, format_plain_decimal, is_valid_yyyymmdd, normalize_input_symbol,
            parse_meritz_order_no_str, parse_positive_whole_qty,
        },
        types::MeritzOrderType,
        write_errors::MeritzOrderError,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{IntentKey, PayloadFingerprint},
};

pub(crate) struct ValidatedMeritzOrderEcon {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) price: Price,
    pub(crate) kr_price_u64: Option<u64>,
    pub(crate) us_price_wire: Option<String>,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) us_venue: Option<MeritzUsVenue>,
}

/// Enforces Meritz double write locks (`spec_verified`, `allow_live_orders`, `!dry_run`) and
/// optional `bound_account` binding before any claim or wire write.
pub(crate) fn enforce_meritz_write_locks(
    transport: &MeritzTransport,
    scope: &Scope,
) -> Result<(), MeritzOrderError> {
    transport.require_mock_for_write()?;
    if !transport.spec_verified {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_spec_unverified",
        ));
    }
    if !transport.allow_live_orders {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_live_orders_disabled",
        ));
    }
    if transport.dry_run {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_dry_run_enabled",
        ));
    }
    if let Some(bound) = transport.bound_account.as_deref() {
        if bound != scope.account_ref {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_bound_account_mismatch",
            ));
        }
    }
    Ok(())
}

/// Validates limit-only, positive whole qty, KR whole-won / US <=4-decimal price, and notional.
pub(crate) fn validate_order_economics(
    scope: &Scope,
    symbol: &str,
    order_type: MeritzOrderType,
    quantity: &Qty,
    price_opt: Option<&Price>,
    configured_us_venue: Option<MeritzUsVenue>,
    requested_us_venue: Option<MeritzUsVenue>,
) -> Result<ValidatedMeritzOrderEcon, MeritzOrderError> {
    if order_type != MeritzOrderType::Limit {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_market_order_unsupported",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, symbol)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(quantity, "meritz_invalid_order_qty")
        .map_err(MeritzOrderError::pre_send_rejected)?;
    let Some(price) = price_opt else {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_limit_price_required",
        ));
    };
    let expected_ccy =
        currency_for_market(scope.market).map_err(MeritzOrderError::pre_send_rejected)?;
    if price.currency() != &expected_ccy {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_price_currency_mismatch",
        ));
    }
    let price_dec = parse_strict_decimal(&price.amount())
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;

    let (kr_price_u64, us_price_wire, us_venue) = match scope.market {
        Market::Kr => {
            if !price_dec.fract().is_zero() {
                return Err(MeritzOrderError::pre_send_rejected(
                    "meritz_kr_price_must_be_whole_won",
                ));
            }
            let whole = u64::try_from(price_dec)
                .map_err(|_| MeritzOrderError::pre_send_rejected("meritz_kr_price_overflow"))?;
            (Some(whole), None, None)
        }
        Market::Us => {
            let norm = price_dec.normalize();
            if norm.scale() > 4 {
                return Err(MeritzOrderError::pre_send_rejected(
                    "meritz_us_price_too_many_decimals",
                ));
            }
            let venue = resolve_us_venue(configured_us_venue, requested_us_venue)?;
            (None, Some(format_plain_decimal(norm)), Some(venue))
        }
        Market::Crypto => {
            return Err(MeritzOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    let notional = Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_order_notional_overflow"))?;
    Ok(ValidatedMeritzOrderEcon {
        norm_symbol,
        qty_u64,
        price: price.clone(),
        kr_price_u64,
        us_price_wire,
        notional,
        currency: expected_ccy,
        us_venue,
    })
}

/// Computes deterministic SHA-256 fingerprint for a Meritz new order request.
pub fn meritz_order_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &MeritzNewOrderRequest,
) -> Result<PayloadFingerprint, MeritzOrderError> {
    intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(MeritzOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "meritz_invalid_order_qty")
        .map_err(MeritzOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = fingerprint_price(request.price.as_ref())?;
    let venue_tag = fingerprint_venue_tag(scope.market, request.us_venue)?;

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "meritz_order_v1");
    hash_common_scope(&mut hasher, scope, intent_key);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, &price_norm);
    hash_field(&mut hasher, price_ccy);
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(MeritzOrderError::from_gate_error)
}

/// Computes deterministic SHA-256 fingerprint for a Meritz modify order request.
pub fn meritz_modify_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &MeritzModifyOrderRequest,
) -> Result<PayloadFingerprint, MeritzOrderError> {
    intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(MeritzOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let (_, orig_no) = parse_meritz_order_no_str(&request.original_order_id)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "meritz_invalid_order_qty")
        .map_err(MeritzOrderError::pre_send_rejected)?;
    let (price_norm, price_ccy) = fingerprint_price(request.price.as_ref())?;
    let venue_tag = fingerprint_venue_tag(scope.market, request.us_venue)?;
    if let Some(date) = request.order_date.as_deref() {
        if !is_valid_yyyymmdd(date) {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_invalid_order_date",
            ));
        }
    }

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "meritz_modify_v1");
    hash_common_scope(&mut hasher, scope, intent_key);
    hash_intent_key(&mut hasher, &request.original_intent_key);
    hash_field(&mut hasher, &orig_no);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, &price_norm);
    hash_field(&mut hasher, price_ccy);
    hash_field(&mut hasher, request.order_date.as_deref().unwrap_or(""));
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(MeritzOrderError::from_gate_error)
}

/// Computes deterministic SHA-256 fingerprint for a Meritz cancel order request.
pub fn meritz_cancel_fingerprint(
    scope: &Scope,
    intent_key: &IntentKey,
    request: &MeritzCancelOrderRequest,
) -> Result<PayloadFingerprint, MeritzOrderError> {
    intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    request
        .original_intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    if scope.account_ref != intent_key.account_id {
        return Err(MeritzOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    let (_, orig_no) = parse_meritz_order_no_str(&request.original_order_id)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "meritz_invalid_cancel_qty")
        .map_err(MeritzOrderError::pre_send_rejected)?;
    let venue_tag = fingerprint_venue_tag(scope.market, request.us_venue)?;
    if let Some(date) = request.order_date.as_deref() {
        if !is_valid_yyyymmdd(date) {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_invalid_order_date",
            ));
        }
    }

    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "meritz_cancel_v1");
    hash_common_scope(&mut hasher, scope, intent_key);
    hash_intent_key(&mut hasher, &request.original_intent_key);
    hash_field(&mut hasher, &orig_no);
    hash_field(&mut hasher, &norm_symbol);
    hash_field(&mut hasher, &qty_u64.to_string());
    hash_field(&mut hasher, request.order_date.as_deref().unwrap_or(""));
    hash_field(&mut hasher, venue_tag);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(MeritzOrderError::from_gate_error)
}

fn fingerprint_price(price_opt: Option<&Price>) -> Result<(String, &str), MeritzOrderError> {
    match price_opt {
        Some(price) => {
            let dec = parse_strict_decimal(&price.amount())
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;
            Ok((dec.normalize().to_string(), price.currency().as_str()))
        }
        None => Ok(("NONE".to_owned(), "")),
    }
}

fn fingerprint_venue_tag(
    market: Market,
    us_venue: Option<MeritzUsVenue>,
) -> Result<&'static str, MeritzOrderError> {
    match market {
        Market::Kr => Ok("KRX"),
        Market::Us => Ok(us_venue.map_or("NONE", MeritzUsVenue::as_order_vendor_code)),
        Market::Crypto => Err(MeritzOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn hash_common_scope(hasher: &mut Sha256, scope: &Scope, intent_key: &IntentKey) {
    hash_field(hasher, scope.venue.as_wire_str());
    hash_field(hasher, scope.market.as_wire_str());
    hash_field(hasher, scope.product.as_wire_str());
    hash_field(hasher, scope.mode.as_wire_str());
    hash_field(hasher, &intent_key.account_id);
    hash_field(hasher, &intent_key.instrument_id);
    hash_field(hasher, intent_key.side.as_wire_str());
}

fn hash_intent_key(hasher: &mut Sha256, key: &IntentKey) {
    hash_field(hasher, &key.round_id);
    hash_field(hasher, &key.account_id);
    hash_field(hasher, &key.strategy_run_id);
    hash_field(hasher, &key.instrument_id);
    hash_field(hasher, key.side.as_wire_str());
    hash_field(hasher, &key.leg_seq.to_string());
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}
