//! Pre-send validation, exact Decimal notional math, and error mappers for Bitget writes.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::bitget::{
        order::{BitgetNewOrderRequest, BitgetOrderError},
        types::{
            bitget_format_plain_decimal, BitgetMarginMode, BitgetOrderUnit, ParsedBitgetSymbol,
        },
    },
    core::{ConnectorError, Product, Scope},
    order::{OrderType, PolicySnapshot, TimeInForce},
    order_gate::OrderGateError,
};

pub(crate) struct BitgetNotionalSummary {
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) requested_qty: Qty,
    pub(crate) check_currency: bool,
    pub(crate) unit: BitgetOrderUnit,
}

pub(crate) fn validate_and_compute_order_notional(
    scope: &Scope,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetNewOrderRequest,
    is_uta: bool,
) -> Result<BitgetNotionalSummary, BitgetOrderError> {
    validate_order_numeric_fields(request)?;
    validate_product_constraints(scope.product, request, is_uta)?;
    let notional = match request.order_type {
        OrderType::Limit => compute_limit_notional(request)?,
        OrderType::Market => compute_market_notional(scope.product, request)?,
    };
    let currency = Currency::new(&parsed.quote)
        .map_err(|_| BitgetOrderError::pre_send_rejected("invalid_bitget_quote_currency"))?;
    let requested_qty = Qty::parse(&bitget_format_plain_decimal(request.qty))
        .map_err(|_| BitgetOrderError::pre_send_rejected("non_positive_bitget_qty"))?;
    let unit = BitgetOrderUnit::for_order(scope.product, request.order_type, request.side);
    Ok(BitgetNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
        unit,
    })
}

pub(crate) fn zero_notional(
    policy: &PolicySnapshot,
    qty: Option<Qty>,
) -> Result<BitgetNotionalSummary, BitgetOrderError> {
    let requested_qty = match qty {
        Some(q) => q,
        None => Qty::parse("0")
            .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_zero_qty_init_failed"))?,
    };
    Ok(BitgetNotionalSummary {
        notional: Decimal::ZERO,
        currency: policy.max_notional.currency().clone(),
        requested_qty,
        check_currency: false,
        unit: BitgetOrderUnit::BaseCoin,
    })
}

pub(crate) fn validate_order_numeric_fields(
    request: &BitgetNewOrderRequest,
) -> Result<(), BitgetOrderError> {
    if request.qty <= Decimal::ZERO {
        return Err(BitgetOrderError::pre_send_rejected(
            "non_positive_bitget_qty",
        ));
    }
    if request.price.is_some_and(|px| px <= Decimal::ZERO) {
        return Err(BitgetOrderError::pre_send_rejected(
            "non_positive_bitget_price",
        ));
    }
    if request.tp_px.is_some_and(|tp| tp <= Decimal::ZERO) {
        return Err(BitgetOrderError::pre_send_rejected(
            "non_positive_bitget_tp_px",
        ));
    }
    if request.sl_px.is_some_and(|sl| sl <= Decimal::ZERO) {
        return Err(BitgetOrderError::pre_send_rejected(
            "non_positive_bitget_sl_px",
        ));
    }
    if request
        .market_reference_price
        .is_some_and(|px| px <= Decimal::ZERO)
    {
        return Err(BitgetOrderError::policy_rejected(
            "bitget_non_positive_market_reference_price",
        ));
    }
    Ok(())
}

fn validate_product_constraints(
    product: Product,
    request: &BitgetNewOrderRequest,
    is_uta: bool,
) -> Result<(), BitgetOrderError> {
    if product != Product::Linear
        && (request.reduce_only || request.margin_mode != BitgetMarginMode::Crossed)
    {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_reduce_only_or_margin_requires_linear",
        ));
    }
    let has_tpsl = request.tp_px.is_some() || request.sl_px.is_some();
    if has_tpsl {
        if product != Product::Linear {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_attached_tpsl_requires_linear",
            ));
        }
        if request.reduce_only {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_attached_tpsl_forbids_reduce_only",
            ));
        }
        if is_uta {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_uta_attached_exits_unsupported",
            ));
        }
    }
    if is_uta && request.margin_mode == BitgetMarginMode::Isolated {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_uta_isolated_margin_unsupported",
        ));
    }
    Ok(())
}

fn compute_limit_notional(request: &BitgetNewOrderRequest) -> Result<Decimal, BitgetOrderError> {
    if request.market_reference_price.is_some() {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_limit_order_forbids_reference_price",
        ));
    }
    if matches!(request.time_in_force, Some(TimeInForce::Day)) {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_unsupported_time_in_force",
        ));
    }
    let px = request
        .price
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_limit_order_requires_price"))?;
    request
        .qty
        .checked_mul(px)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_order_notional_overflow"))
}

fn compute_market_notional(
    product: Product,
    request: &BitgetNewOrderRequest,
) -> Result<Decimal, BitgetOrderError> {
    if request.price.is_some() {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_market_order_forbids_price",
        ));
    }
    if request.time_in_force.is_some() {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_market_order_forbids_time_in_force",
        ));
    }
    if BitgetOrderUnit::for_order(product, OrderType::Market, request.side)
        == BitgetOrderUnit::QuoteCoin
    {
        if request.market_reference_price.is_some() {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_quote_coin_market_forbids_reference_price",
            ));
        }
        return Ok(request.qty);
    }
    let ref_px = request.market_reference_price.ok_or_else(|| {
        BitgetOrderError::policy_rejected("bitget_market_reference_price_required")
    })?;
    request
        .qty
        .checked_mul(ref_px)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_order_notional_overflow"))
}

pub(crate) fn map_gate_error(err: OrderGateError) -> BitgetOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            BitgetOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => BitgetOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => BitgetOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => BitgetOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => {
            BitgetOrderError::LedgerUnavailable { reason }
        }
        OrderGateError::ClockFailure => BitgetOrderError::ClockFailure,
    }
}

pub(crate) fn map_connector_error(err: ConnectorError) -> BitgetOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => BitgetOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => BitgetOrderError::PreSendRejected { reason },
        ConnectorError::WriteDisabled { reason } => BitgetOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => BitgetOrderError::ClockFailure,
    }
}
