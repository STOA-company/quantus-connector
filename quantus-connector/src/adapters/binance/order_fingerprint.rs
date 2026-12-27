//! Deterministic SHA-256 fingerprinting and `clientAlgoId` derivation for Binance writes.
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::binance::{
        order::{
            BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest,
            BinanceNewOrderRequest,
        },
        order_outcomes::BinanceOrderError,
        order_validate::validate_order_numeric_fields,
        read_types::{BinanceAlgoExitKind, BinanceWorkingType},
        types::{
            binance_is_valid_client_id, format_plain_decimal, parse_binance_symbol,
            BinancePositionSide,
        },
    },
    core::{is_safe_identifier, ConnectorError, Scope},
    order::{IntentKey, PayloadFingerprint, TimeInForce},
    order_gate::OrderGateError,
};

/// Derives a deterministic 32-character ASCII `clientAlgoId` (`qsl...` / `qtp...`) bound to
/// `(parent_client_order_id, exit_kind, exit_intent_key)`.
pub fn binance_protection_client_algo_id(
    parent_client_order_id: &str,
    exit_kind: BinanceAlgoExitKind,
    exit_intent_key: &IntentKey,
) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "binance_algo_id_v1");
    hash_field(&mut hasher, parent_client_order_id);
    hash_field(&mut hasher, exit_kind.short_tag());
    hash_intent_key(&mut hasher, exit_intent_key);
    let digest = hex::encode(hasher.finalize());
    let suffix: String = digest.chars().take(29).collect();
    format!("q{}{suffix}", exit_kind.short_tag())
}

/// Computes the deterministic SHA-256 fingerprint for a Binance Spot/Linear new-order request.
pub fn binance_order_fingerprint(
    scope: &Scope,
    request: &BinanceNewOrderRequest,
) -> Result<PayloadFingerprint, BinanceOrderError> {
    let parsed =
        parse_binance_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    validate_order_numeric_fields(request)?;
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "binance_order_v1", scope);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    hash_field(&mut hasher, request.size.unit_tag());
    hash_field(&mut hasher, &format_plain_decimal(request.size.amount()));
    hash_opt_decimal(&mut hasher, request.price);
    hash_opt_str(
        &mut hasher,
        request.time_in_force.map(TimeInForce::as_wire_str),
    );
    hash_field(&mut hasher, if request.reduce_only { "1" } else { "0" });
    hash_opt_str(
        &mut hasher,
        request.position_side.map(BinancePositionSide::as_wire_str),
    );
    hash_opt_str(&mut hasher, request.client_order_id.as_deref());
    hash_opt_decimal(&mut hasher, request.market_reference_price);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint for a Binance cancel-order request.
pub fn binance_cancel_fingerprint(
    scope: &Scope,
    request: &BinanceCancelOrderRequest,
) -> Result<PayloadFingerprint, BinanceOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_binance_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    if !is_safe_identifier(&request.order_id) {
        return Err(BinanceOrderError::pre_send_rejected(
            "invalid_binance_order_id",
        ));
    }
    if let Some(cid) = &request.orig_client_order_id {
        if !binance_is_valid_client_id(cid) {
            return Err(BinanceOrderError::pre_send_rejected(
                "invalid_binance_client_order_id",
            ));
        }
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "binance_cancel_v1", scope);
    hash_intent_key(&mut hasher, &request.original_intent_key);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &request.order_id);
    hash_opt_str(&mut hasher, request.orig_client_order_id.as_deref());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint binding a Linear protective exit leg to its parent order.
pub fn binance_attached_exit_fingerprint(
    scope: &Scope,
    request: &BinanceAttachedExitRequest,
) -> Result<PayloadFingerprint, BinanceOrderError> {
    request
        .parent_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_binance_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    if !binance_is_valid_client_id(&request.parent_client_order_id) {
        return Err(BinanceOrderError::pre_send_rejected(
            "invalid_binance_parent_client_order_id",
        ));
    }
    if request.quantity <= Decimal::ZERO || request.trigger_price <= Decimal::ZERO {
        return Err(BinanceOrderError::pre_send_rejected(
            "non_positive_binance_exit_params",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "binance_attached_exit_v1", scope);
    hash_intent_key(&mut hasher, &request.parent_intent_key);
    hash_field(&mut hasher, &request.parent_client_order_id);
    hash_opt_str(&mut hasher, request.parent_order_id.as_deref());
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.exit_kind.as_wire_str());
    hash_field(&mut hasher, &format_plain_decimal(request.quantity));
    hash_field(&mut hasher, &format_plain_decimal(request.trigger_price));
    hash_opt_str(
        &mut hasher,
        request.working_type.map(BinanceWorkingType::as_wire_str),
    );
    hash_opt_str(
        &mut hasher,
        request.position_side.map(BinancePositionSide::as_wire_str),
    );
    hash_opt_str(&mut hasher, request.client_algo_id.as_deref());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint for a Linear single algo-order cancel request.
pub fn binance_cancel_algo_fingerprint(
    scope: &Scope,
    request: &BinanceCancelAlgoOrderRequest,
) -> Result<PayloadFingerprint, BinanceOrderError> {
    request
        .original_exit_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_binance_symbol(scope.product, &request.symbol).map_err(map_connector_error)?;
    if !is_safe_identifier(&request.algo_id) {
        return Err(BinanceOrderError::pre_send_rejected(
            "invalid_binance_algo_id",
        ));
    }
    if let Some(cid) = &request.client_algo_id {
        if !binance_is_valid_client_id(cid) {
            return Err(BinanceOrderError::pre_send_rejected(
                "invalid_binance_client_algo_id",
            ));
        }
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "binance_cancel_algo_v1", scope);
    hash_intent_key(&mut hasher, &request.original_exit_intent_key);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &request.algo_id);
    hash_opt_str(&mut hasher, request.client_algo_id.as_deref());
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

fn hash_intent_key(hasher: &mut Sha256, key: &IntentKey) {
    hash_field(hasher, &key.round_id);
    hash_field(hasher, &key.account_id);
    hash_field(hasher, &key.strategy_run_id);
    hash_field(hasher, &key.instrument_id);
    hash_field(hasher, key.side.as_wire_str());
    hash_field(hasher, &key.leg_seq.to_string());
}

fn hash_opt_decimal(hasher: &mut Sha256, value: Option<Decimal>) {
    match value {
        Some(dec) => hash_field(hasher, &format!("some:{}", format_plain_decimal(dec))),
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

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, BinanceOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}

pub(crate) fn map_gate_error(err: OrderGateError) -> BinanceOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            BinanceOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => BinanceOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => BinanceOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => BinanceOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => {
            BinanceOrderError::LedgerUnavailable { reason }
        }
        OrderGateError::ClockFailure => BinanceOrderError::ClockFailure,
    }
}

pub(crate) fn map_connector_error(err: ConnectorError) -> BinanceOrderError {
    match err {
        ConnectorError::InvalidConfig { reason } => BinanceOrderError::InvalidConfig { reason },
        ConnectorError::Unsupported { reason } => BinanceOrderError::PreSendRejected { reason },
        ConnectorError::WriteDisabled { reason } => BinanceOrderError::PolicyRejected { reason },
        ConnectorError::ClockFailure => BinanceOrderError::ClockFailure,
    }
}
