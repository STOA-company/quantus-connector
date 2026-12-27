//! Deterministic Bybit V5 SHA-256 payload fingerprinting and exact Decimal notional computation.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::bybit::{
        order::{BybitCancelOrderRequest, BybitNewOrderRequest, BybitOrderError},
        types::{is_valid_order_link_id, parse_bybit_symbol, BybitMarketUnit, ParsedBybitSymbol},
    },
    core::{is_safe_identifier, ConnectorError, Product, Scope},
    order::{IntentKey, OrderSide, OrderType, PayloadFingerprint, PolicySnapshot, TimeInForce},
    order_gate::OrderGateError,
};

pub(crate) struct BybitNotionalSummary {
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) requested_qty: Qty,
    pub(crate) check_currency: bool,
}

pub(crate) fn resolve_spot_market_unit(
    side: OrderSide,
    explicit: Option<BybitMarketUnit>,
) -> BybitMarketUnit {
    explicit.unwrap_or(match side {
        OrderSide::Buy => BybitMarketUnit::QuoteCoin,
        OrderSide::Sell => BybitMarketUnit::BaseCoin,
    })
}

pub(crate) fn resolve_order_link_id(
    intent_key: &IntentKey,
    explicit: Option<&str>,
) -> Result<String, BybitOrderError> {
    match explicit {
        Some(id) => {
            if !is_valid_order_link_id(id) {
                return Err(BybitOrderError::pre_send_rejected(
                    "invalid_bybit_order_link_id",
                ));
            }
            Ok(id.to_owned())
        }
        None => Ok(intent_key.client_order_id()),
    }
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every economic parameter
/// of a Bybit V5 new-order request (including `market_reference_price`, `market_unit`,
/// `reduce_only`, attached `tp_px`/`sl_px`, and `order_link_id`).
pub fn bybit_order_fingerprint(
    scope: &Scope,
    request: &BybitNewOrderRequest,
) -> Result<PayloadFingerprint, BybitOrderError> {
    let parsed = parse_bybit_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    validate_order_numeric_fields(request)?;
    if let Some(link_id) = &request.order_link_id {
        if !is_valid_order_link_id(link_id) {
            return Err(BybitOrderError::pre_send_rejected(
                "invalid_bybit_order_link_id",
            ));
        }
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bybit_order_v1", scope);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, &request.qty.normalize().to_string());
    hash_opt_decimal(&mut hasher, request.price);
    hash_opt_str(
        &mut hasher,
        request.time_in_force.map(TimeInForce::as_wire_str),
    );
    hash_opt_str(
        &mut hasher,
        request.market_unit.map(BybitMarketUnit::as_wire_str),
    );
    hash_field(&mut hasher, if request.reduce_only { "1" } else { "0" });
    hash_opt_decimal(&mut hasher, request.tp_px);
    hash_opt_decimal(&mut hasher, request.sl_px);
    hash_opt_str(&mut hasher, request.order_link_id.as_deref());
    hash_opt_decimal(&mut hasher, request.market_reference_price);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic lowercase SHA-256 fingerprint of a Bybit V5 cancel-order request.
pub fn bybit_cancel_fingerprint(
    scope: &Scope,
    request: &BybitCancelOrderRequest,
) -> Result<PayloadFingerprint, BybitOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed = parse_bybit_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    if !is_safe_identifier(&request.order_id) {
        return Err(BybitOrderError::pre_send_rejected("invalid_bybit_order_id"));
    }
    if let Some(link_id) = &request.order_link_id {
        if !is_valid_order_link_id(link_id) {
            return Err(BybitOrderError::pre_send_rejected(
                "invalid_bybit_order_link_id",
            ));
        }
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bybit_cancel_v1", scope);
    hash_field(&mut hasher, &request.original_intent_key.round_id);
    hash_field(&mut hasher, &request.original_intent_key.account_id);
    hash_field(&mut hasher, &request.original_intent_key.strategy_run_id);
    hash_field(&mut hasher, &request.original_intent_key.instrument_id);
    hash_field(&mut hasher, request.original_intent_key.side.as_wire_str());
    hash_field(
        &mut hasher,
        &request.original_intent_key.leg_seq.to_string(),
    );
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &request.order_id);
    hash_opt_str(&mut hasher, request.order_link_id.as_deref());
    finalize_fingerprint(hasher)
}

/// Validates Spot/Linear order constraints and computes exact Decimal notional against `policy.max_notional`.
pub(crate) fn validate_and_compute_order_notional(
    scope: &Scope,
    parsed: &ParsedBybitSymbol,
    request: &BybitNewOrderRequest,
) -> Result<BybitNotionalSummary, BybitOrderError> {
    validate_order_numeric_fields(request)?;
    validate_product_constraints(scope.product, request)?;
    let notional = match request.order_type {
        OrderType::Limit => compute_limit_notional(request)?,
        OrderType::Market => compute_market_notional(scope.product, request)?,
    };
    let currency = Currency::new(&parsed.quote)
        .map_err(|_| BybitOrderError::pre_send_rejected("invalid_bybit_quote_currency"))?;
    let requested_qty = Qty::parse(&request.qty.normalize().to_string())
        .map_err(|_| BybitOrderError::pre_send_rejected("non_positive_bybit_qty"))?;
    Ok(BybitNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
    })
}

pub(crate) fn zero_bybit_cancel_notional(
    policy: &PolicySnapshot,
) -> Result<BybitNotionalSummary, BybitOrderError> {
    let requested_qty = Qty::parse("0")
        .map_err(|_| BybitOrderError::pre_send_rejected("bybit_cancel_qty_init_failed"))?;
    Ok(BybitNotionalSummary {
        notional: Decimal::ZERO,
        currency: policy.max_notional.currency().clone(),
        requested_qty,
        check_currency: false,
    })
}

fn validate_order_numeric_fields(request: &BybitNewOrderRequest) -> Result<(), BybitOrderError> {
    if request.qty <= Decimal::ZERO {
        return Err(BybitOrderError::pre_send_rejected("non_positive_bybit_qty"));
    }
    if let Some(px) = request.price {
        if px <= Decimal::ZERO {
            return Err(BybitOrderError::pre_send_rejected(
                "non_positive_bybit_price",
            ));
        }
    }
    if let Some(tp) = request.tp_px {
        if tp <= Decimal::ZERO {
            return Err(BybitOrderError::pre_send_rejected(
                "non_positive_bybit_tp_px",
            ));
        }
    }
    if let Some(sl) = request.sl_px {
        if sl <= Decimal::ZERO {
            return Err(BybitOrderError::pre_send_rejected(
                "non_positive_bybit_sl_px",
            ));
        }
    }
    if let Some(ref_px) = request.market_reference_price {
        if ref_px <= Decimal::ZERO {
            return Err(BybitOrderError::policy_rejected(
                "bybit_non_positive_market_reference_price",
            ));
        }
    }
    Ok(())
}

fn validate_product_constraints(
    product: Product,
    request: &BybitNewOrderRequest,
) -> Result<(), BybitOrderError> {
    if request.reduce_only && product != Product::Linear {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_reduce_only_requires_linear",
        ));
    }
    let is_spot_market = product == Product::Spot && request.order_type == OrderType::Market;
    if request.market_unit.is_some() && !is_spot_market {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_market_unit_only_for_spot_market",
        ));
    }
    let has_tpsl = request.tp_px.is_some() || request.sl_px.is_some();
    if has_tpsl {
        if product != Product::Linear {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_attached_tpsl_requires_linear",
            ));
        }
        if request.reduce_only {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_attached_tpsl_forbids_reduce_only",
            ));
        }
    }
    Ok(())
}

fn compute_limit_notional(request: &BybitNewOrderRequest) -> Result<Decimal, BybitOrderError> {
    if request.market_reference_price.is_some() {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_limit_order_forbids_reference_price",
        ));
    }
    if matches!(request.time_in_force, Some(TimeInForce::Day)) {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_unsupported_time_in_force",
        ));
    }
    let px = request
        .price
        .ok_or_else(|| BybitOrderError::pre_send_rejected("bybit_limit_order_requires_price"))?;
    request
        .qty
        .checked_mul(px)
        .ok_or_else(|| BybitOrderError::pre_send_rejected("bybit_order_notional_overflow"))
}

fn compute_market_notional(
    product: Product,
    request: &BybitNewOrderRequest,
) -> Result<Decimal, BybitOrderError> {
    if request.price.is_some() {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_market_order_forbids_price",
        ));
    }
    if request.time_in_force.is_some() {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_market_order_forbids_time_in_force",
        ));
    }
    let is_spot_quote_coin = product == Product::Spot
        && resolve_spot_market_unit(request.side, request.market_unit)
            == BybitMarketUnit::QuoteCoin;
    if is_spot_quote_coin {
        if request.market_reference_price.is_some() {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_quote_coin_market_forbids_reference_price",
            ));
        }
        return Ok(request.qty);
    }
    let ref_px = request
        .market_reference_price
        .ok_or_else(|| BybitOrderError::policy_rejected("bybit_market_reference_price_required"))?;
    request
        .qty
        .checked_mul(ref_px)
        .ok_or_else(|| BybitOrderError::pre_send_rejected("bybit_order_notional_overflow"))
}

fn hash_scope_prefix(hasher: &mut Sha256, tag: &str, scope: &Scope) {
    hash_field(hasher, tag);
    hash_field(hasher, scope.venue.as_wire_str());
    hash_field(hasher, scope.market.as_wire_str());
    hash_field(hasher, scope.product.as_wire_str());
    hash_field(hasher, scope.mode.as_wire_str());
    hash_field(hasher, &scope.account_ref);
}

fn hash_opt_decimal(hasher: &mut Sha256, value: Option<Decimal>) {
    match value {
        Some(dec) => hash_field(hasher, &format!("some:{}", dec.normalize())),
        None => hash_field(hasher, "none"),
    }
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hash_field(hasher, "some");
            hash_field(hasher, text);
        }
        None => hash_field(hasher, "none"),
    }
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, BybitOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}

pub(crate) fn map_gate_error(err: OrderGateError) -> BybitOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            BybitOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => BybitOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => BybitOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => BybitOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => {
            BybitOrderError::LedgerUnavailable { reason }
        }
        OrderGateError::ClockFailure => BybitOrderError::ClockFailure,
    }
}

pub(crate) fn map_connector_error(err: ConnectorError) -> BybitOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => BybitOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => BybitOrderError::PreSendRejected { reason },
        ConnectorError::WriteDisabled { reason } => BybitOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => BybitOrderError::ClockFailure,
    }
}
