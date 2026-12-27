//! NH write safety locks and KR/US cash limit order & cancel pre-validation.
use qb_types::{Currency, Price};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{
        env::NhKrVenue,
        errors::NhOrderError,
        http::NhTransport,
        order::{NhCancelOrderRequest, NhNewOrderRequest},
        order_fingerprint::effective_kr_venue,
        order_gate::NhWriteGuard,
        order_parse::{parse_positive_whole_qty, parse_prefixed_order_id},
        read_parse::{currency_for_market, normalize_input_symbol},
    },
    core::{parse_strict_decimal, Market, Scope},
    order::OrderType,
};

pub(crate) struct ValidatedNhOrder {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) kr_venue: Option<NhKrVenue>,
    pub(crate) kr_wire_price: u64,
    pub(crate) kr_wire_amt: u64,
    pub(crate) us_wire_price: Option<String>,
    pub(crate) price: Price,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
}

pub(crate) struct ValidatedNhCancel {
    pub(crate) exact_order_id: String,
    pub(crate) original_order_no: u64,
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) currency: Currency,
}

/// Enforces NH mandatory write safety locks before any ledger claim or HTTP call.
pub(crate) fn enforce_nh_write_locks(transport: &NhTransport) -> Result<(), NhOrderError> {
    transport.require_mock_for_write()?;
    if transport.dry_run {
        return Err(NhOrderError::policy_rejected("nh_dry_run_active"));
    }
    Ok(())
}

/// Validates NH KR/US cash limit order economics (rejects market orders and KR `UNT` venue).
pub(crate) fn validate_new_order_economics(
    transport: &NhTransport,
    scope: &Scope,
    request: &NhNewOrderRequest,
) -> Result<ValidatedNhOrder, NhOrderError> {
    if request.order_type != OrderType::Limit {
        return Err(NhOrderError::pre_send_rejected(
            "nh_market_order_not_supported",
        ));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "nh_invalid_order_qty")
        .map_err(NhOrderError::pre_send_rejected)?;
    let currency = currency_for_market(scope.market).map_err(NhOrderError::pre_send_rejected)?;
    let Some(price) = &request.price else {
        return Err(NhOrderError::pre_send_rejected("nh_limit_price_required"));
    };
    let price_dec = parse_positive_price(price, &currency, "nh_invalid_order_price")?;
    let notional = Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_order_notional_overflow"))?;

    let base = BaseOrderEcon {
        norm_symbol,
        qty_u64,
        price,
        price_dec,
        notional,
        currency,
    };
    match scope.market {
        Market::Kr => validate_kr_order(transport, request, base),
        Market::Us => validate_us_order(request, base),
        Market::Crypto => Err(NhOrderError::pre_send_rejected("unsupported_market")),
    }
}

struct BaseOrderEcon<'a> {
    norm_symbol: String,
    qty_u64: u64,
    price: &'a Price,
    price_dec: Decimal,
    notional: Decimal,
    currency: Currency,
}

fn validate_kr_order(
    transport: &NhTransport,
    request: &NhNewOrderRequest,
    base: BaseOrderEcon<'_>,
) -> Result<ValidatedNhOrder, NhOrderError> {
    let kr_venue = effective_kr_venue(request.kr_venue);
    if request.kr_venue.is_none() && transport.kr_venue != NhKrVenue::Krx {
        return Err(NhOrderError::pre_send_rejected(
            "nh_kr_venue_approval_mismatch",
        ));
    }
    if kr_venue != transport.kr_venue {
        return Err(NhOrderError::pre_send_rejected("nh_order_venue_mismatch"));
    }
    if !kr_venue.supports_orders() {
        return Err(NhOrderError::pre_send_rejected(
            "nh_unt_order_not_supported",
        ));
    }
    if !base.price_dec.fract().is_zero() {
        return Err(NhOrderError::pre_send_rejected(
            "nh_kr_price_must_be_whole_won",
        ));
    }
    let kr_wire_price = u64::try_from(base.price_dec)
        .map_err(|_| NhOrderError::pre_send_rejected("nh_kr_price_overflow"))?;
    let kr_wire_amt = kr_wire_price
        .checked_mul(base.qty_u64)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_kr_orr_amt_overflow"))?;
    Ok(ValidatedNhOrder {
        norm_symbol: base.norm_symbol,
        qty_u64: base.qty_u64,
        kr_venue: Some(kr_venue),
        kr_wire_price,
        kr_wire_amt,
        us_wire_price: None,
        price: base.price.clone(),
        notional: base.notional,
        currency: base.currency,
    })
}

fn validate_us_order(
    request: &NhNewOrderRequest,
    base: BaseOrderEcon<'_>,
) -> Result<ValidatedNhOrder, NhOrderError> {
    if request.kr_venue.is_some() {
        return Err(NhOrderError::pre_send_rejected("nh_us_forbids_kr_venue"));
    }
    let scaled = base
        .price_dec
        .checked_mul(Decimal::from(100))
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_us_price_overflow"))?;
    if !scaled.fract().is_zero() {
        return Err(NhOrderError::pre_send_rejected(
            "nh_us_price_exceeds_two_decimals",
        ));
    }
    Ok(ValidatedNhOrder {
        norm_symbol: base.norm_symbol,
        qty_u64: base.qty_u64,
        kr_venue: None,
        kr_wire_price: 0,
        kr_wire_amt: 0,
        us_wire_price: Some(base.price_dec.normalize().to_string()),
        price: base.price.clone(),
        notional: base.notional,
        currency: base.currency,
    })
}

/// Validates cancel inputs, distinct intent key, prefixed order ID, venue, and positive whole qty.
pub(crate) fn validate_cancel_inputs(
    transport: &NhTransport,
    guard: &NhWriteGuard<'_>,
    request: &NhCancelOrderRequest,
) -> Result<ValidatedNhCancel, NhOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(NhOrderError::from_gate_error)?;
    if &request.original_intent_key == guard.intent_key {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != guard.scope.account_ref {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_account_mismatch",
        ));
    }
    if guard.scope.market == Market::Kr && !transport.kr_venue.supports_orders() {
        return Err(NhOrderError::pre_send_rejected(
            "nh_unt_cancel_not_supported",
        ));
    }
    let (exact_order_id, original_order_no) =
        parse_prefixed_order_id(guard.scope.market, &request.order_id)
            .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_cancel_order_id"))?;
    let norm_symbol = normalize_input_symbol(guard.scope.market, &request.symbol)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "nh_invalid_cancel_qty")
        .map_err(NhOrderError::pre_send_rejected)?;
    let currency =
        currency_for_market(guard.scope.market).map_err(NhOrderError::pre_send_rejected)?;
    Ok(ValidatedNhCancel {
        exact_order_id,
        original_order_no,
        norm_symbol,
        qty_u64,
        currency,
    })
}

fn parse_positive_price(
    price: &Price,
    expected_currency: &Currency,
    err_reason: &str,
) -> Result<Decimal, NhOrderError> {
    if price.currency() != expected_currency {
        return Err(NhOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(dec) = parse_strict_decimal(&price.amount()) else {
        return Err(NhOrderError::pre_send_rejected(err_reason));
    };
    if dec <= Decimal::ZERO {
        return Err(NhOrderError::pre_send_rejected(err_reason));
    }
    Ok(dec)
}
