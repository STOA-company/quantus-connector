//! LS safety-lock checks and economic pre-validation for KR/US new orders and cancels.
use qb_types::{Currency, Price};
use rust_decimal::Decimal;

use crate::{
    adapters::ls::{
        env::LsUsVenue,
        errors::LsOrderError,
        http::LsTransport,
        order::{LsCancelOrderRequest, LsNewOrderRequest},
        order_gate::LsWriteGuard,
        parse::{
            canonical_ls_order_id, currency_for_market, is_valid_yyyymmdd, normalize_input_symbol,
            parse_ls_order_no_u64, parse_positive_whole_qty,
        },
        types::LsOrderType,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::OrderSide,
};

pub(crate) struct ValidatedLsOrder {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) kr_wire_price: u64,
    pub(crate) us_wire_price: Option<Decimal>,
    pub(crate) us_venue: Option<LsUsVenue>,
    pub(crate) ord_dt: Option<String>,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
}

pub(crate) struct ValidatedLsCancel {
    pub(crate) canonical_order_id: String,
    pub(crate) original_order_no: u64,
    pub(crate) norm_symbol: String,
    pub(crate) original_side: OrderSide,
    pub(crate) qty_u64: u64,
    pub(crate) us_venue: Option<LsUsVenue>,
    pub(crate) ord_dt: Option<String>,
    pub(crate) currency: Currency,
}

/// Enforces LS mandatory write safety locks before any ledger claim or HTTP call:
/// 1. Mock environment + loopback host
/// 2. `dry_run == false`
/// 3. `writes_verified == true`
/// 4. Strict `bound_account == Some(scope.account_ref)`
pub(crate) fn enforce_ls_write_locks(
    transport: &LsTransport,
    scope: &Scope,
) -> Result<(), LsOrderError> {
    transport.require_mock_for_write()?;
    if transport.dry_run {
        return Err(LsOrderError::policy_rejected("ls_dry_run_active"));
    }
    if !transport.writes_verified {
        return Err(LsOrderError::pre_send_rejected("ls_writes_not_verified"));
    }
    let Some(bound) = transport.bound_account.as_deref() else {
        return Err(LsOrderError::pre_send_rejected("ls_bound_account_missing"));
    };
    if bound != scope.account_ref {
        return Err(LsOrderError::pre_send_rejected("ls_bound_account_mismatch"));
    }
    Ok(())
}

/// Validates KR (`00`/`03`) or US (limit-only, venue + explicit `ord_dt` required) order economics.
pub(crate) fn validate_new_order_economics(
    transport: &LsTransport,
    scope: &Scope,
    request: &LsNewOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<ValidatedLsOrder, LsOrderError> {
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "ls_invalid_order_qty")
        .map_err(LsOrderError::pre_send_rejected)?;
    let currency = currency_for_market(scope.market).map_err(LsOrderError::pre_send_rejected)?;
    match scope.market {
        Market::Kr => validate_kr_order(
            request,
            market_reference_price,
            norm_symbol,
            qty_u64,
            currency,
        ),
        Market::Us => validate_us_order(
            transport,
            request,
            market_reference_price,
            norm_symbol,
            qty_u64,
            currency,
        ),
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn validate_kr_order(
    request: &LsNewOrderRequest,
    market_reference_price: Option<&Price>,
    norm_symbol: String,
    qty_u64: u64,
    currency: Currency,
) -> Result<ValidatedLsOrder, LsOrderError> {
    if request.us_venue.is_some() {
        return Err(LsOrderError::pre_send_rejected("ls_kr_forbids_us_venue"));
    }
    match request.order_type {
        LsOrderType::Limit => {
            if market_reference_price.is_some() {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_limit_order_forbids_reference_price",
                ));
            }
            let Some(price) = &request.price else {
                return Err(LsOrderError::pre_send_rejected("ls_limit_price_required"));
            };
            let price_dec = parse_positive_price(price, &currency, "ls_invalid_order_price")?;
            if !price_dec.fract().is_zero() {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_kr_price_must_be_whole_won",
                ));
            }
            let kr_wire_price = u64::try_from(price_dec)
                .map_err(|_| LsOrderError::pre_send_rejected("ls_kr_price_overflow"))?;
            let notional = compute_notional(qty_u64, price_dec)?;
            Ok(ValidatedLsOrder {
                norm_symbol,
                qty_u64,
                kr_wire_price,
                us_wire_price: None,
                us_venue: None,
                ord_dt: None,
                notional,
                currency,
            })
        }
        LsOrderType::Market => {
            if request.price.is_some() {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_market_order_forbids_price",
                ));
            }
            let Some(ref_price) = market_reference_price else {
                return Err(LsOrderError::policy_rejected(
                    "ls_market_reference_price_required",
                ));
            };
            let ref_dec =
                parse_positive_price(ref_price, &currency, "ls_invalid_market_reference_price")?;
            let notional = compute_notional(qty_u64, ref_dec)?;
            Ok(ValidatedLsOrder {
                norm_symbol,
                qty_u64,
                kr_wire_price: 0,
                us_wire_price: None,
                us_venue: None,
                ord_dt: None,
                notional,
                currency,
            })
        }
    }
}

fn validate_us_order(
    transport: &LsTransport,
    request: &LsNewOrderRequest,
    market_reference_price: Option<&Price>,
    norm_symbol: String,
    qty_u64: u64,
    currency: Currency,
) -> Result<ValidatedLsOrder, LsOrderError> {
    if request.order_type != LsOrderType::Limit {
        return Err(LsOrderError::pre_send_rejected("ls_us_limit_orders_only"));
    }
    if market_reference_price.is_some() {
        return Err(LsOrderError::pre_send_rejected(
            "ls_limit_order_forbids_reference_price",
        ));
    }
    let venue = resolve_us_write_venue(transport.us_venue, request.us_venue)?;
    let ord_dt = validate_us_ord_dt(transport.order_date.as_deref(), request.ord_dt.as_deref())?;
    let Some(price) = &request.price else {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_limit_price_required",
        ));
    };
    let price_dec = parse_positive_price(price, &currency, "ls_invalid_order_price")?;
    let notional = compute_notional(qty_u64, price_dec)?;
    Ok(ValidatedLsOrder {
        norm_symbol,
        qty_u64,
        kr_wire_price: 0,
        us_wire_price: Some(price_dec),
        us_venue: Some(venue),
        ord_dt: Some(ord_dt),
        notional,
        currency,
    })
}

/// Validates cancel inputs, distinct intent key, venue, explicit US `ord_dt`, and positive qty.
pub(crate) fn validate_cancel_inputs(
    transport: &LsTransport,
    guard: &LsWriteGuard<'_>,
    request: &LsCancelOrderRequest,
) -> Result<ValidatedLsCancel, LsOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(LsOrderError::from_gate_error)?;
    if &request.original_intent_key == guard.intent_key {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != guard.scope.account_ref {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_account_mismatch",
        ));
    }
    let canonical_order_id = canonical_ls_order_id(&request.order_id)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_order_no"))?;
    let original_order_no = parse_ls_order_no_u64(&request.order_id)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(guard.scope.market, &request.symbol)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "ls_invalid_cancel_qty")
        .map_err(LsOrderError::pre_send_rejected)?;
    let currency =
        currency_for_market(guard.scope.market).map_err(LsOrderError::pre_send_rejected)?;
    let (us_venue, ord_dt) = match guard.scope.market {
        Market::Kr => {
            if request.us_venue.is_some() {
                return Err(LsOrderError::pre_send_rejected("ls_kr_forbids_us_venue"));
            }
            (None, None)
        }
        Market::Us => {
            let venue = resolve_us_write_venue(transport.us_venue, request.us_venue)?;
            let dt =
                validate_us_ord_dt(transport.order_date.as_deref(), request.ord_dt.as_deref())?;
            (Some(venue), Some(dt))
        }
        Market::Crypto => return Err(LsOrderError::pre_send_rejected("unsupported_market")),
    };
    Ok(ValidatedLsCancel {
        canonical_order_id,
        original_order_no,
        norm_symbol,
        original_side: request.original_intent_key.side,
        qty_u64,
        us_venue,
        ord_dt,
        currency,
    })
}

fn resolve_us_write_venue(
    configured: Option<LsUsVenue>,
    requested: Option<LsUsVenue>,
) -> Result<LsUsVenue, LsOrderError> {
    let Some(req) = requested else {
        return Err(LsOrderError::pre_send_rejected("ls_us_venue_required"));
    };
    if let Some(cfg) = configured {
        if cfg != req {
            return Err(LsOrderError::pre_send_rejected("ls_us_venue_mismatch"));
        }
    }
    Ok(req)
}

fn validate_us_ord_dt(
    configured: Option<&str>,
    requested: Option<&str>,
) -> Result<String, LsOrderError> {
    let req = requested
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_explicit_ord_dt_required"))?;
    if !is_valid_yyyymmdd(req) {
        return Err(LsOrderError::pre_send_rejected("invalid_ls_order_date"));
    }
    if let Some(cfg) = configured {
        if cfg != req {
            return Err(LsOrderError::pre_send_rejected("ls_us_ord_dt_mismatch"));
        }
    }
    Ok(req.to_owned())
}

fn parse_positive_price(
    price: &Price,
    expected_currency: &Currency,
    err_reason: &str,
) -> Result<Decimal, LsOrderError> {
    if price.currency() != expected_currency {
        return Err(LsOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(dec) = parse_strict_decimal(&price.amount()) else {
        return Err(LsOrderError::pre_send_rejected(err_reason));
    };
    if dec <= Decimal::ZERO {
        return Err(LsOrderError::pre_send_rejected(err_reason));
    }
    Ok(dec)
}

fn compute_notional(qty_u64: u64, price_dec: Decimal) -> Result<Decimal, LsOrderError> {
    Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_order_notional_overflow"))
}
