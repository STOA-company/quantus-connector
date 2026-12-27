//! Deterministic Toss SHA-256 payload fingerprinting and shared error mappers.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::toss::{
        order::{
            TossCancelOrderRequest, TossNewOrderRequest, TossOrderError, TossOrderKind,
            TossTimeInForce,
        },
        types::format_toss_decimal,
    },
    core::{is_clean_text, is_safe_identifier, ConnectorError, Scope},
    order::PayloadFingerprint,
    order_gate::OrderGateError,
};

pub(crate) struct TossNotionalSummary {
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) requested_qty: Qty,
    pub(crate) check_currency: bool,
}

/// Computes the deterministic lowercase SHA-256 fingerprint binding every economic parameter of a
/// Toss new-order request, including `market_reference_price` (never transmitted on wire JSON).
pub fn toss_order_fingerprint(
    scope: &Scope,
    request: &TossNewOrderRequest,
) -> Result<PayloadFingerprint, TossOrderError> {
    if !is_clean_text(&request.symbol) {
        return Err(TossOrderError::pre_send_rejected("toss_invalid_symbol"));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "toss_order_v1", scope);
    hash_field(&mut hasher, &request.symbol);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.kind.tag_str());
    match request.kind {
        TossOrderKind::Limit { quantity, price } | TossOrderKind::Close { quantity, price } => {
            hash_field(&mut hasher, &quantity.to_string());
            hash_field(&mut hasher, &format_toss_decimal(price));
        }
        TossOrderKind::Market { quantity } => {
            hash_field(&mut hasher, &quantity.to_string());
        }
        TossOrderKind::AmountMarketBuy { order_amount } => {
            hash_field(&mut hasher, &format_toss_decimal(order_amount));
        }
        TossOrderKind::FractionalMarketSell { fractional_qty } => {
            hash_field(&mut hasher, &format_toss_decimal(fractional_qty));
        }
    }
    hash_opt_str(
        &mut hasher,
        request.time_in_force.map(TossTimeInForce::as_wire_str),
    );
    hash_opt_decimal(&mut hasher, request.market_reference_price);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic lowercase SHA-256 fingerprint of a Toss cancel-order request.
pub fn toss_cancel_fingerprint(
    scope: &Scope,
    request: &TossCancelOrderRequest,
) -> Result<PayloadFingerprint, TossOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if !is_clean_text(&request.symbol) {
        return Err(TossOrderError::pre_send_rejected("toss_invalid_symbol"));
    }
    if !is_safe_identifier(&request.order_id) {
        return Err(TossOrderError::pre_send_rejected("invalid_toss_order_id"));
    }
    if request.quantity <= Decimal::ZERO {
        return Err(TossOrderError::pre_send_rejected(
            "toss_non_positive_cancel_quantity",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "toss_cancel_v1", scope);
    hash_field(&mut hasher, &request.original_intent_key.round_id);
    hash_field(&mut hasher, &request.original_intent_key.account_id);
    hash_field(&mut hasher, &request.original_intent_key.strategy_run_id);
    hash_field(&mut hasher, &request.original_intent_key.instrument_id);
    hash_field(&mut hasher, request.original_intent_key.side.as_wire_str());
    hash_field(
        &mut hasher,
        &request.original_intent_key.leg_seq.to_string(),
    );
    hash_field(&mut hasher, &request.symbol);
    hash_field(&mut hasher, &request.order_id);
    hash_field(&mut hasher, &format_toss_decimal(request.quantity));
    finalize_fingerprint(hasher)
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
        Some(dec) => hash_field(hasher, &format!("some:{}", format_toss_decimal(dec))),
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

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, TossOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}

pub(crate) fn map_gate_error(err: OrderGateError) -> TossOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            TossOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => TossOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => TossOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => TossOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => {
            TossOrderError::LedgerUnavailable { reason }
        }
        OrderGateError::ClockFailure => TossOrderError::ClockFailure,
    }
}

pub(crate) fn map_connector_error(err: ConnectorError) -> TossOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => TossOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => TossOrderError::PreSendRejected { reason },
        ConnectorError::WriteDisabled { reason } => TossOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => TossOrderError::ClockFailure,
    }
}
