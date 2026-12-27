//! Pre-send validation and exact Decimal notional calculation for Binance new orders.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        order::{BinanceNewOrderRequest, BinanceOrderSize},
        order_outcomes::BinanceOrderError,
        types::{binance_is_valid_client_id, format_plain_decimal, ParsedBinanceSymbol},
    },
    core::{Product, Scope},
    order::{IntentKey, OrderSide, OrderType, PolicySnapshot, TimeInForce},
};

pub(crate) struct BinanceNotionalSummary {
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) requested_qty: Qty,
    pub(crate) check_currency: bool,
}

pub(crate) fn resolve_client_order_id(
    intent_key: &IntentKey,
    explicit: Option<&str>,
) -> Result<String, BinanceOrderError> {
    match explicit {
        Some(id) => {
            if !binance_is_valid_client_id(id) {
                return Err(BinanceOrderError::pre_send_rejected(
                    "invalid_binance_client_order_id",
                ));
            }
            Ok(id.to_owned())
        }
        None => Ok(intent_key.client_order_id()),
    }
}

pub(crate) fn validate_order_numeric_fields(
    request: &BinanceNewOrderRequest,
) -> Result<(), BinanceOrderError> {
    if request.size.amount() <= Decimal::ZERO {
        return Err(BinanceOrderError::pre_send_rejected(
            "non_positive_binance_qty",
        ));
    }
    if let Some(px) = request.price {
        if px <= Decimal::ZERO {
            return Err(BinanceOrderError::pre_send_rejected(
                "non_positive_binance_price",
            ));
        }
    }
    if let Some(ref_px) = request.market_reference_price {
        if ref_px <= Decimal::ZERO {
            return Err(BinanceOrderError::policy_rejected(
                "binance_non_positive_market_reference_price",
            ));
        }
    }
    if let Some(cid) = &request.client_order_id {
        if !binance_is_valid_client_id(cid) {
            return Err(BinanceOrderError::pre_send_rejected(
                "invalid_binance_client_order_id",
            ));
        }
    }
    Ok(())
}

/// Validates Spot/Linear unit & order constraints and computes exact Decimal notional.
pub(crate) fn validate_and_compute_order_notional(
    scope: &Scope,
    parsed: &ParsedBinanceSymbol,
    request: &BinanceNewOrderRequest,
) -> Result<BinanceNotionalSummary, BinanceOrderError> {
    validate_order_numeric_fields(request)?;
    validate_product_constraints(scope.product, request)?;
    let notional = match request.order_type {
        OrderType::Limit => compute_limit_notional(request)?,
        OrderType::Market => compute_market_notional(scope.product, request)?,
    };
    let currency = Currency::new(&parsed.quote)
        .map_err(|_| BinanceOrderError::pre_send_rejected("invalid_binance_quote_currency"))?;
    let requested_qty = Qty::parse(&format_plain_decimal(request.size.amount()))
        .map_err(|_| BinanceOrderError::pre_send_rejected("non_positive_binance_qty"))?;
    Ok(BinanceNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
    })
}

fn validate_product_constraints(
    product: Product,
    request: &BinanceNewOrderRequest,
) -> Result<(), BinanceOrderError> {
    match product {
        Product::Spot => {
            if request.reduce_only {
                return Err(BinanceOrderError::pre_send_rejected(
                    "binance_reduce_only_requires_linear",
                ));
            }
            if request.position_side.is_some() {
                return Err(BinanceOrderError::pre_send_rejected(
                    "binance_position_side_requires_linear",
                ));
            }
            match request.size {
                BinanceOrderSize::Contracts(_) => Err(BinanceOrderError::pre_send_rejected(
                    "binance_contracts_requires_linear",
                )),
                BinanceOrderSize::QuoteBudget(_) => {
                    if request.order_type != OrderType::Market || request.side != OrderSide::Buy {
                        return Err(BinanceOrderError::pre_send_rejected(
                            "binance_quote_budget_requires_spot_market_buy",
                        ));
                    }
                    Ok(())
                }
                BinanceOrderSize::BaseQuantity(_) => Ok(()),
            }
        }
        Product::Linear => match request.size {
            BinanceOrderSize::Contracts(_) => Ok(()),
            BinanceOrderSize::BaseQuantity(_) | BinanceOrderSize::QuoteBudget(_) => Err(
                BinanceOrderError::pre_send_rejected("binance_linear_requires_contracts"),
            ),
        },
        Product::Future | Product::Option => Err(BinanceOrderError::pre_send_rejected(
            "unsupported_binance_product",
        )),
    }
}

fn compute_limit_notional(request: &BinanceNewOrderRequest) -> Result<Decimal, BinanceOrderError> {
    if request.market_reference_price.is_some() {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_limit_order_forbids_reference_price",
        ));
    }
    if matches!(request.time_in_force, Some(TimeInForce::Day)) {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_unsupported_time_in_force",
        ));
    }
    let px = request.price.ok_or_else(|| {
        BinanceOrderError::pre_send_rejected("binance_limit_order_requires_price")
    })?;
    request
        .size
        .amount()
        .checked_mul(px)
        .ok_or_else(|| BinanceOrderError::pre_send_rejected("binance_order_notional_overflow"))
}

fn compute_market_notional(
    product: Product,
    request: &BinanceNewOrderRequest,
) -> Result<Decimal, BinanceOrderError> {
    if request.price.is_some() {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_market_order_forbids_price",
        ));
    }
    if request.time_in_force.is_some() {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_market_order_forbids_time_in_force",
        ));
    }
    if product == Product::Spot && matches!(request.size, BinanceOrderSize::QuoteBudget(_)) {
        if request.market_reference_price.is_some() {
            return Err(BinanceOrderError::pre_send_rejected(
                "binance_quote_budget_forbids_reference_price",
            ));
        }
        return Ok(request.size.amount());
    }
    let ref_px = request.market_reference_price.ok_or_else(|| {
        BinanceOrderError::policy_rejected("binance_market_reference_price_required")
    })?;
    request
        .size
        .amount()
        .checked_mul(ref_px)
        .ok_or_else(|| BinanceOrderError::pre_send_rejected("binance_order_notional_overflow"))
}

pub(crate) fn zero_binance_cancel_notional(
    policy: &PolicySnapshot,
) -> Result<BinanceNotionalSummary, BinanceOrderError> {
    let requested_qty = Qty::parse("0")
        .map_err(|_| BinanceOrderError::pre_send_rejected("binance_cancel_qty_init_failed"))?;
    Ok(BinanceNotionalSummary {
        notional: Decimal::ZERO,
        currency: policy.max_notional.currency().clone(),
        requested_qty,
        check_currency: false,
    })
}
