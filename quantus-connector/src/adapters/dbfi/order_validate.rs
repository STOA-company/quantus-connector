//! DBFI safety-lock checks and economic pre-validation for KR/US new orders and cancels.
use qb_types::{Currency, Price};
use rust_decimal::Decimal;

use crate::{
    adapters::dbfi::{
        env::{resolve_us_venue, DbfiKrVenue},
        errors::DbfiOrderError,
        http::DbfiTransport,
        order::{DbfiCancelOrderRequest, DbfiNewOrderRequest},
        order_gate::DbfiWriteGuard,
        read_parse::{
            currency_for_market, normalize_input_symbol, parse_positive_order_no_str,
            parse_positive_whole_qty,
        },
        types::DbfiOrderType,
    },
    core::{parse_strict_decimal, Market, Scope},
};

pub(crate) struct ValidatedDbfiOrder {
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) kr_wire_price: u64,
    pub(crate) us_wire_price: Option<String>,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
}

pub(crate) struct ValidatedDbfiCancel {
    pub(crate) original_order_no: u64,
    pub(crate) norm_symbol: String,
    pub(crate) qty_u64: u64,
    pub(crate) currency: Currency,
}

/// Enforces DBFI mandatory write safety locks before any ledger claim or HTTP call:
/// 1. Mock environment + allowlisted host (blocks Prod & live hosts)
/// 2. `dry_run == false`
/// 3. `demo_verified == true` (positive demo proof required in mock/demo mode)
pub(crate) fn enforce_dbfi_write_locks(transport: &DbfiTransport) -> Result<(), DbfiOrderError> {
    transport.require_mock_for_write()?;
    if transport.dry_run {
        return Err(DbfiOrderError::policy_rejected("dbfi_dry_run_active"));
    }
    if !transport.demo_verified {
        return Err(DbfiOrderError::pre_send_rejected("dbfi_demo_not_verified"));
    }
    Ok(())
}

/// Validates KR (`00`/`03`/`81`) or US (limit-only, venue required) order economics and notional.
pub(crate) fn validate_new_order_economics(
    transport: &DbfiTransport,
    scope: &Scope,
    request: &DbfiNewOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<ValidatedDbfiOrder, DbfiOrderError> {
    let norm_symbol = normalize_input_symbol(scope.market, &request.symbol)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "dbfi_invalid_order_qty")
        .map_err(DbfiOrderError::pre_send_rejected)?;
    let currency = currency_for_market(scope.market).map_err(DbfiOrderError::pre_send_rejected)?;
    match scope.market {
        Market::Kr => validate_kr_order(
            transport,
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
        Market::Crypto => Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn validate_kr_order(
    transport: &DbfiTransport,
    request: &DbfiNewOrderRequest,
    market_reference_price: Option<&Price>,
    norm_symbol: String,
    qty_u64: u64,
    currency: Currency,
) -> Result<ValidatedDbfiOrder, DbfiOrderError> {
    if request.kr_venue == Some(DbfiKrVenue::Nxt) {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_demo_nxt_unsupported",
        ));
    }
    if request.us_venue.is_some() {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_kr_forbids_us_venue",
        ));
    }
    match request.order_type {
        DbfiOrderType::Limit => {
            if market_reference_price.is_some() {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_limit_order_forbids_reference_price",
                ));
            }
            let Some(price) = &request.price else {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_limit_price_required",
                ));
            };
            let price_dec = parse_positive_price(price, &currency, "dbfi_invalid_order_price")?;
            if !price_dec.fract().is_zero() {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_kr_price_must_be_whole_won",
                ));
            }
            let kr_wire_price = u64::try_from(price_dec)
                .map_err(|_| DbfiOrderError::pre_send_rejected("dbfi_kr_price_overflow"))?;
            let notional = compute_notional(qty_u64, price_dec)?;
            Ok(ValidatedDbfiOrder {
                norm_symbol,
                qty_u64,
                kr_wire_price,
                us_wire_price: None,
                notional,
                currency,
            })
        }
        DbfiOrderType::Market | DbfiOrderType::Close => {
            if request.order_type == DbfiOrderType::Close && !transport.allow_close_orders {
                return Err(DbfiOrderError::policy_rejected(
                    "dbfi_close_order_policy_disabled",
                ));
            }
            if request.price.is_some() {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_non_limit_order_forbids_price",
                ));
            }
            let Some(ref_price) = market_reference_price else {
                return Err(DbfiOrderError::policy_rejected(
                    "dbfi_market_reference_price_required",
                ));
            };
            let ref_dec =
                parse_positive_price(ref_price, &currency, "dbfi_invalid_market_reference_price")?;
            let notional = compute_notional(qty_u64, ref_dec)?;
            Ok(ValidatedDbfiOrder {
                norm_symbol,
                qty_u64,
                kr_wire_price: 0,
                us_wire_price: None,
                notional,
                currency,
            })
        }
    }
}

fn validate_us_order(
    transport: &DbfiTransport,
    request: &DbfiNewOrderRequest,
    market_reference_price: Option<&Price>,
    norm_symbol: String,
    qty_u64: u64,
    currency: Currency,
) -> Result<ValidatedDbfiOrder, DbfiOrderError> {
    if request.kr_venue.is_some() {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_us_forbids_kr_venue",
        ));
    }
    if request.order_type != DbfiOrderType::Limit {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_us_limit_orders_only",
        ));
    }
    if market_reference_price.is_some() {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_limit_order_forbids_reference_price",
        ));
    }
    let _venue = resolve_us_venue(transport.us_venue, request.us_venue)?;
    let Some(price) = &request.price else {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_us_limit_price_required",
        ));
    };
    let price_dec = parse_positive_price(price, &currency, "dbfi_invalid_order_price")?;
    let notional = compute_notional(qty_u64, price_dec)?;
    Ok(ValidatedDbfiOrder {
        norm_symbol,
        qty_u64,
        kr_wire_price: 0,
        us_wire_price: Some(price_dec.normalize().to_string()),
        notional,
        currency,
    })
}

/// Validates cancel request fields, distinct intent key, venue, and whole positive quantity.
pub(crate) fn validate_cancel_inputs(
    transport: &DbfiTransport,
    guard: &DbfiWriteGuard<'_>,
    request: &DbfiCancelOrderRequest,
) -> Result<ValidatedDbfiCancel, DbfiOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(DbfiOrderError::from_gate_error)?;
    if &request.original_intent_key == guard.intent_key {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != guard.scope.account_ref {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_account_mismatch",
        ));
    }
    let original_order_no = parse_positive_order_no_str(&request.order_id)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(guard.scope.market, &request.symbol)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "dbfi_invalid_cancel_qty")
        .map_err(DbfiOrderError::pre_send_rejected)?;
    let currency =
        currency_for_market(guard.scope.market).map_err(DbfiOrderError::pre_send_rejected)?;
    match guard.scope.market {
        Market::Kr => {
            if request.kr_venue == Some(DbfiKrVenue::Nxt) {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_demo_nxt_unsupported",
                ));
            }
        }
        Market::Us => {
            let _venue = resolve_us_venue(transport.us_venue, request.us_venue)?;
        }
        Market::Crypto => return Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(ValidatedDbfiCancel {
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
) -> Result<Decimal, DbfiOrderError> {
    if price.currency() != expected_currency {
        return Err(DbfiOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(dec) = parse_strict_decimal(&price.amount()) else {
        return Err(DbfiOrderError::pre_send_rejected(err_reason));
    };
    if dec <= Decimal::ZERO {
        return Err(DbfiOrderError::pre_send_rejected(err_reason));
    }
    Ok(dec)
}

fn compute_notional(qty_u64: u64, price_dec: Decimal) -> Result<Decimal, DbfiOrderError> {
    Decimal::from(qty_u64)
        .checked_mul(price_dec)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_order_notional_overflow"))
}
