//! Order/cancel validation, precision/session rules, and exact Decimal notional computation.
use qb_types::{time::UtcInstant, Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::toss::{
        env::{market_currency_str, validate_toss_symbol},
        order::{
            TossCancelOrderRequest, TossNewOrderRequest, TossOrderError, TossOrderKind,
            TossTimeInForce,
        },
        order_fingerprint::{map_connector_error, map_gate_error, TossNotionalSummary},
        order_gate::TossWriteGuard,
        session::in_toss_us_fractional_session,
        types::{format_toss_decimal, TossOrderSnapshot},
    },
    core::{is_safe_identifier, Market, Scope},
    order::{
        IntentKey, LedgerRecord, OrderLedgerPort, OrderSide, PayloadFingerprint, PolicySnapshot,
    },
    order_gate::PayloadConflict,
};

/// Checks if a cancel intent was already persisted so retries return `AlreadyRecorded` with 0 HTTP.
pub(crate) async fn check_existing_cancel_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, TossOrderError> {
    let existing = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Ok(None),
        Err(err) => return Err(TossOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if &existing.fingerprint != fingerprint {
        return Err(TossOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: intent_key.clone(),
            existing_fingerprint: existing.fingerprint,
            requested_fingerprint: fingerprint.clone(),
        })));
    }
    Ok(Some(Box::new(existing)))
}

/// Validates order type, precision, US fractional session window, and reference price rules,
/// returning the exact Decimal notional and ledger `requested_qty`.
pub(crate) fn validate_and_compute_toss_notional(
    scope: &Scope,
    request: &TossNewOrderRequest,
    now: UtcInstant,
) -> Result<TossNotionalSummary, TossOrderError> {
    drop(validate_toss_symbol(scope.market, &request.symbol).map_err(map_connector_error)?);
    if matches!(request.kind, TossOrderKind::Close { .. })
        || request.time_in_force == Some(TossTimeInForce::Cls)
    {
        return Err(TossOrderError::pre_send_rejected(
            "toss_close_order_unsupported",
        ));
    }
    if request
        .market_reference_price
        .is_some_and(|ref_px| ref_px <= Decimal::ZERO)
    {
        return Err(TossOrderError::policy_rejected(
            "toss_non_positive_market_reference_price",
        ));
    }
    let ccy_code = market_currency_str(scope.market).map_err(map_connector_error)?;
    let currency = Currency::new(ccy_code)
        .map_err(|_| TossOrderError::pre_send_rejected("toss_invalid_order_currency"))?;

    let (notional, qty_text) = match request.kind {
        TossOrderKind::Limit { quantity, price } => {
            validate_limit_order(scope.market, request, quantity, price)?
        }
        TossOrderKind::Market { quantity } => {
            validate_whole_market_order(scope.market, request, quantity)?
        }
        TossOrderKind::AmountMarketBuy { order_amount } => {
            validate_amount_market_buy(scope.market, request, order_amount, now)?
        }
        TossOrderKind::FractionalMarketSell { fractional_qty } => {
            validate_fractional_market_sell(scope.market, request, fractional_qty, now)?
        }
        TossOrderKind::Close { .. } => {
            return Err(TossOrderError::pre_send_rejected(
                "toss_close_order_unsupported",
            ));
        }
    };
    let requested_qty = Qty::parse(&qty_text)
        .map_err(|_| TossOrderError::pre_send_rejected("toss_invalid_requested_qty"))?;
    Ok(TossNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
    })
}

pub(crate) fn zero_toss_cancel_notional(
    policy: &PolicySnapshot,
) -> Result<TossNotionalSummary, TossOrderError> {
    let requested_qty = Qty::parse("0")
        .map_err(|_| TossOrderError::pre_send_rejected("toss_cancel_qty_init_failed"))?;
    Ok(TossNotionalSummary {
        notional: Decimal::ZERO,
        currency: policy.max_notional.currency().clone(),
        requested_qty,
        check_currency: false,
    })
}

pub(crate) fn validate_cancel_request_basics(
    guard: &TossWriteGuard<'_>,
    request: &TossCancelOrderRequest,
    symbol: &str,
) -> Result<(), TossOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.original_intent_key == guard.intent_key {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != guard.scope.account_ref {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_account_mismatch",
        ));
    }
    if request.original_intent_key.instrument_id != symbol {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_symbol_mismatch",
        ));
    }
    if !is_safe_identifier(&request.order_id) {
        return Err(TossOrderError::pre_send_rejected("invalid_toss_order_id"));
    }
    if request.quantity <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_cancel_quantity",
        ));
    }
    if guard.scope.market == Market::Kr && !request.quantity.fract().is_zero() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_kr_cancel_qty_must_be_integer",
        ));
    }
    Ok(())
}

pub(crate) fn verify_full_remaining_quantity(
    open_rows: &[TossOrderSnapshot],
    request: &TossCancelOrderRequest,
) -> Result<(), TossOrderError> {
    let matches: Vec<&TossOrderSnapshot> = open_rows
        .iter()
        .filter(|row| row.order_id == request.order_id && row.symbol == request.symbol)
        .collect();
    let row = match matches.as_slice() {
        [] => {
            return Err(TossOrderError::pre_send_rejected(
                "toss_cancel_open_order_not_found",
            ));
        }
        [only] => *only,
        _ => {
            return Err(TossOrderError::pre_send_rejected(
                "toss_cancel_ambiguous_open_order",
            ));
        }
    };
    let Some(qty) = row.quantity else {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_unestablished_remaining_quantity",
        ));
    };
    let Some(remaining) = qty.checked_sub(row.filled) else {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_invalid_remaining_quantity",
        ));
    };
    if remaining <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_no_remaining_quantity",
        ));
    }
    if request.quantity != remaining {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_requires_full_remaining_quantity",
        ));
    }
    Ok(())
}

fn validate_limit_order(
    market: Market,
    request: &TossNewOrderRequest,
    quantity: u64,
    price: Decimal,
) -> Result<(Decimal, String), TossOrderError> {
    if request.market_reference_price.is_some() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_limit_order_forbids_reference_price",
        ));
    }
    if quantity == 0 {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_quantity",
        ));
    }
    if price <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected("toss_non_positive_price"));
    }
    if market == Market::Kr && !price.fract().is_zero() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_kr_limit_price_must_be_integer",
        ));
    }
    let notional = Decimal::from(quantity)
        .checked_mul(price)
        .ok_or_else(|| TossOrderError::pre_send_rejected("toss_order_notional_overflow"))?;
    Ok((notional, quantity.to_string()))
}

fn validate_whole_market_order(
    market: Market,
    request: &TossNewOrderRequest,
    quantity: u64,
) -> Result<(Decimal, String), TossOrderError> {
    if market == Market::Us {
        return Err(TossOrderError::pre_send_rejected(
            "toss_us_pilot_limit_only",
        ));
    }
    if quantity == 0 {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_quantity",
        ));
    }
    let ref_px = request
        .market_reference_price
        .ok_or_else(|| TossOrderError::policy_rejected("toss_market_reference_price_required"))?;
    let notional = Decimal::from(quantity)
        .checked_mul(ref_px)
        .ok_or_else(|| TossOrderError::pre_send_rejected("toss_order_notional_overflow"))?;
    Ok((notional, quantity.to_string()))
}

fn validate_amount_market_buy(
    market: Market,
    request: &TossNewOrderRequest,
    order_amount: Decimal,
    now: UtcInstant,
) -> Result<(Decimal, String), TossOrderError> {
    if market != Market::Us {
        return Err(TossOrderError::pre_send_rejected("toss_fractional_us_only"));
    }
    if request.side != OrderSide::Buy {
        return Err(TossOrderError::pre_send_rejected(
            "toss_amount_buy_requires_buy_side",
        ));
    }
    if request.time_in_force.is_some() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_amount_order_forbids_time_in_force",
        ));
    }
    if request.market_reference_price.is_some() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_amount_order_forbids_reference_price",
        ));
    }
    if order_amount <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_order_amount",
        ));
    }
    if order_amount.normalize().scale() > 2 {
        return Err(TossOrderError::pre_send_rejected(
            "toss_amount_scale_exceeded",
        ));
    }
    if !in_toss_us_fractional_session(now) {
        return Err(TossOrderError::pre_send_rejected(
            "toss_fractional_outside_session",
        ));
    }
    Ok((order_amount, "0".to_owned()))
}

fn validate_fractional_market_sell(
    market: Market,
    request: &TossNewOrderRequest,
    fractional_qty: Decimal,
    now: UtcInstant,
) -> Result<(Decimal, String), TossOrderError> {
    if market != Market::Us {
        return Err(TossOrderError::pre_send_rejected("toss_fractional_us_only"));
    }
    if request.side != OrderSide::Sell {
        return Err(TossOrderError::pre_send_rejected(
            "toss_fractional_sell_requires_sell_side",
        ));
    }
    if fractional_qty <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_quantity",
        ));
    }
    if fractional_qty.fract().is_zero() {
        return Err(TossOrderError::pre_send_rejected(
            "toss_fractional_sell_requires_fractional_qty",
        ));
    }
    if fractional_qty.normalize().scale() > 6 {
        return Err(TossOrderError::pre_send_rejected(
            "toss_fractional_qty_scale_exceeded",
        ));
    }
    if !in_toss_us_fractional_session(now) {
        return Err(TossOrderError::pre_send_rejected(
            "toss_fractional_outside_session",
        ));
    }
    let ref_px = request
        .market_reference_price
        .ok_or_else(|| TossOrderError::policy_rejected("toss_market_reference_price_required"))?;
    let notional = fractional_qty
        .checked_mul(ref_px)
        .ok_or_else(|| TossOrderError::pre_send_rejected("toss_order_notional_overflow"))?;
    Ok((notional, format_toss_decimal(fractional_qty)))
}
