//! Deterministic Bitget SHA-256 payload fingerprints, `clientOid` derivation, and notional math.
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::bitget::{
        order::{
            BitgetAttachedExitRequest, BitgetCancelAlgoOrderRequest, BitgetCancelOrderRequest,
            BitgetNewOrderRequest, BitgetOrderError, BitgetSetLeverageRequest,
            BitgetSetMarginModeRequest,
        },
        types::{
            bitget_format_plain_decimal, bitget_is_valid_client_oid, parse_bitget_symbol,
            BitgetExitKind, BitgetOrderUnit,
        },
    },
    core::{is_safe_identifier, Scope},
    order::{IntentKey, PayloadFingerprint, TimeInForce},
};

pub(crate) use crate::adapters::bitget::order_validate::{
    map_connector_error, map_gate_error, validate_and_compute_order_notional,
    validate_order_numeric_fields, zero_notional, BitgetNotionalSummary,
};

/// Deterministic protective exit `clientOid` matching the reference client:
/// `f"q{kind}{sha256(f'{parent}|{kind}|{cumulative.normalize()}')[:29]}"` (32 ASCII chars).
pub fn bitget_protection_client_oid(
    parent_id: &str,
    exit_kind: BitgetExitKind,
    cumulative_filled_qty: Decimal,
) -> String {
    let kind = exit_kind.as_short_str();
    let norm = format_py_decimal_normalize(cumulative_filled_qty);
    let payload = format!("{parent_id}|{kind}|{norm}");
    let digest = hex::encode(Sha256::digest(payload.as_bytes()));
    let prefix: String = digest.chars().take(29).collect();
    format!("q{kind}{prefix}")
}

/// Formats `Decimal` identically to Python `str(Decimal(str(x)).normalize())`
/// (IBM General Decimal Arithmetic `to-scientific-string`, e.g. `10 -> "1E+1"`, `0.2500 -> "0.25"`).
fn format_py_decimal_normalize(value: Decimal) -> String {
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value.is_zero() {
        return format!("{sign}0");
    }
    let norm = value.normalize();
    let raw_digits = norm.mantissa().unsigned_abs().to_string();
    let trimmed = raw_digits.trim_end_matches('0');
    let stripped = i64::try_from(raw_digits.len().saturating_sub(trimmed.len())).unwrap_or(0);
    let exp = -i64::from(norm.scale()) + stripped;
    let digit_len = i64::try_from(trimmed.len()).unwrap_or(1);
    let adjusted = exp + digit_len - 1;
    if exp <= 0 && adjusted >= -6 {
        if exp == 0 {
            return format!("{sign}{trimmed}");
        }
        if adjusted >= 0 {
            let split = usize::try_from(adjusted + 1).unwrap_or(trimmed.len());
            let left = trimmed.get(..split).unwrap_or(trimmed);
            let right = trimmed.get(split..).unwrap_or("");
            return format!("{sign}{left}.{right}");
        }
        let zeros = usize::try_from(-adjusted - 1).unwrap_or(0);
        return format!("{sign}0.{}{trimmed}", "0".repeat(zeros));
    }
    let exp_sign = if adjusted >= 0 { '+' } else { '-' };
    let exp_mag = adjusted.unsigned_abs();
    if trimmed.len() == 1 {
        format!("{sign}{trimmed}E{exp_sign}{exp_mag}")
    } else {
        let head = trimmed.get(..1).unwrap_or(trimmed);
        let tail = trimmed.get(1..).unwrap_or("");
        format!("{sign}{head}.{tail}E{exp_sign}{exp_mag}")
    }
}

pub(crate) fn resolve_client_oid(
    intent_key: &IntentKey,
    explicit: Option<&str>,
) -> Result<String, BitgetOrderError> {
    match explicit {
        Some(id) => {
            if !bitget_is_valid_client_oid(id) {
                return Err(BitgetOrderError::pre_send_rejected(
                    "invalid_bitget_client_oid",
                ));
            }
            Ok(id.to_owned())
        }
        None => {
            let derived = intent_key.client_order_id();
            if !bitget_is_valid_client_oid(&derived) {
                return Err(BitgetOrderError::pre_send_rejected(
                    "invalid_bitget_client_oid",
                ));
            }
            Ok(derived)
        }
    }
}

/// Computes the deterministic SHA-256 fingerprint binding all economic fields of a new order.
pub fn bitget_order_fingerprint(
    scope: &Scope,
    request: &BitgetNewOrderRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    validate_order_numeric_fields(request)?;
    if let Some(cid) = &request.client_oid {
        if !bitget_is_valid_client_oid(cid) {
            return Err(BitgetOrderError::pre_send_rejected(
                "invalid_bitget_client_oid",
            ));
        }
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_order_v1", scope);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, request.order_type.as_wire_str());
    let unit = BitgetOrderUnit::for_order(scope.product, request.order_type, request.side);
    hash_field(&mut hasher, unit.as_wire_str());
    hash_field(&mut hasher, &bitget_format_plain_decimal(request.qty));
    hash_opt_decimal(&mut hasher, request.price);
    hash_opt_str(
        &mut hasher,
        request.time_in_force.map(TimeInForce::as_wire_str),
    );
    hash_field(&mut hasher, request.margin_mode.as_wire_str());
    hash_field(&mut hasher, if request.reduce_only { "1" } else { "0" });
    hash_opt_decimal(&mut hasher, request.tp_px);
    hash_opt_decimal(&mut hasher, request.sl_px);
    hash_opt_str(&mut hasher, request.client_oid.as_deref());
    hash_opt_decimal(&mut hasher, request.market_reference_price);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a cancel-order request.
pub fn bitget_cancel_fingerprint(
    scope: &Scope,
    request: &BitgetCancelOrderRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    if !is_safe_identifier(&request.order_id) {
        return Err(BitgetOrderError::pre_send_rejected(
            "invalid_bitget_order_id",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_cancel_v1", scope);
    hash_intent_key(&mut hasher, &request.original_intent_key);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &request.order_id);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a linear attached TP/SL exit request.
pub fn bitget_attached_exit_fingerprint(
    scope: &Scope,
    request: &BitgetAttachedExitRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    request
        .parent_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    if request.qty <= Decimal::ZERO
        || request.cumulative_filled_qty <= Decimal::ZERO
        || request.trigger_price <= Decimal::ZERO
        || request.already_protected_qty < Decimal::ZERO
    {
        return Err(BitgetOrderError::pre_send_rejected(
            "invalid_bitget_exit_numeric",
        ));
    }
    for prior_key in &request.prior_exit_intent_keys {
        prior_key.validate().map_err(map_gate_error)?;
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_attached_exit_v1", scope);
    hash_intent_key(&mut hasher, &request.parent_intent_key);
    hash_field(&mut hasher, &request.parent_order_id);
    hash_field(&mut hasher, &request.parent_client_oid);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.entry_side.as_wire_str());
    hash_field(&mut hasher, request.exit_kind.as_short_str());
    hash_field(&mut hasher, &bitget_format_plain_decimal(request.qty));
    hash_field(
        &mut hasher,
        &bitget_format_plain_decimal(request.cumulative_filled_qty),
    );
    hash_field(
        &mut hasher,
        &bitget_format_plain_decimal(request.trigger_price),
    );
    hash_field(
        &mut hasher,
        &bitget_format_plain_decimal(request.already_protected_qty),
    );
    hash_field(
        &mut hasher,
        &request.prior_exit_intent_keys.len().to_string(),
    );
    for prior_key in &request.prior_exit_intent_keys {
        hash_intent_key(&mut hasher, prior_key);
    }
    hash_opt_str(&mut hasher, request.client_oid.as_deref());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a `cancel-plan-order` request.
pub fn bitget_cancel_algo_fingerprint(
    scope: &Scope,
    request: &BitgetCancelAlgoOrderRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    request
        .original_exit_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    if !is_safe_identifier(&request.algo_id) {
        return Err(BitgetOrderError::pre_send_rejected(
            "invalid_bitget_algo_id",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_cancel_algo_v1", scope);
    hash_intent_key(&mut hasher, &request.original_exit_intent_key);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &request.algo_id);
    hash_field(&mut hasher, request.plan_type.as_wire_str());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a `set-margin-mode` request.
pub fn bitget_margin_mode_fingerprint(
    scope: &Scope,
    request: &BitgetSetMarginModeRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_margin_mode_v1", scope);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, request.margin_mode.as_wire_str());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a `set-leverage` request.
pub fn bitget_leverage_fingerprint(
    scope: &Scope,
    request: &BitgetSetLeverageRequest,
) -> Result<PayloadFingerprint, BitgetOrderError> {
    let parsed =
        parse_bitget_symbol(scope.product, false, &request.symbol).map_err(map_connector_error)?;
    if request.leverage <= Decimal::ZERO {
        return Err(BitgetOrderError::pre_send_rejected(
            "non_positive_bitget_leverage",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "bitget_leverage_v1", scope);
    hash_field(&mut hasher, &parsed.canonical);
    hash_field(&mut hasher, &bitget_format_plain_decimal(request.leverage));
    hash_field(&mut hasher, request.margin_mode.as_wire_str());
    hash_opt_str(&mut hasher, request.hold_side.map(|h| h.as_wire_str()));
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
        Some(dec) => hash_field(
            hasher,
            &format!("some:{}", bitget_format_plain_decimal(dec)),
        ),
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

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, BitgetOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}
