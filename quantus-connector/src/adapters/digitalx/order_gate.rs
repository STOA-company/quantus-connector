//! Validation, SHA-256 fingerprinting, and double-evidence policy gate for DigitalX orders.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::digitalx::{
        order::{
            invalid_req, DigitalXCancelOrderRequest, DigitalXNewOrderRequest, DigitalXOrderError,
            DigitalXWriteGuard, ValidatedDigitalXOrder,
        },
        types::{
            digitalx_is_valid_client_order_id, digitalx_to_native_symbol, DigitalXOrderType,
            DigitalXStp, DigitalXTimeInForce,
        },
    },
    core::{is_clean_text, is_safe_identifier, Mode},
    order::{IntentKey, OrderSide, PayloadFingerprint},
};

pub(crate) fn validate_new_order(
    request: &DigitalXNewOrderRequest,
    intent_key: &IntentKey,
) -> Result<ValidatedDigitalXOrder, DigitalXOrderError> {
    let native_symbol = digitalx_to_native_symbol(&request.symbol)
        .map_err(|_| invalid_req("digitalx_invalid_symbol"))?;
    let quote_currency = request
        .symbol
        .split_once('/')
        .map(|(_, q)| q.to_ascii_uppercase())
        .ok_or_else(|| invalid_req("digitalx_invalid_symbol"))?;
    let tif = resolve_and_check_tif(request)?;
    if request.amount <= Decimal::ZERO {
        return Err(invalid_req("digitalx_non_positive_amount"));
    }
    let quote_buy = request.side == OrderSide::Buy
        && matches!(
            request.order_type,
            DigitalXOrderType::Market | DigitalXOrderType::Best
        );
    let (price_wire, notional) = validate_price_and_notional(request, quote_buy)?;
    if let Some(pct) = request.price_protection_percent {
        if !(1..=100).contains(&pct) {
            return Err(invalid_req("digitalx_invalid_price_protection_percent"));
        }
    }
    let client_order_id = match &request.client_order_id {
        Some(cid) => {
            if !digitalx_is_valid_client_order_id(cid) {
                return Err(invalid_req("digitalx_invalid_client_order_id"));
            }
            cid.clone()
        }
        None => intent_key.client_order_id(),
    };
    Ok(ValidatedDigitalXOrder {
        native_symbol,
        quote_currency,
        tif,
        quote_buy,
        amount_wire: request.amount.normalize().to_string(),
        price_wire,
        notional,
        client_order_id,
    })
}

fn resolve_and_check_tif(
    req: &DigitalXNewOrderRequest,
) -> Result<DigitalXTimeInForce, DigitalXOrderError> {
    let tif = match req.order_type {
        DigitalXOrderType::Limit => req.time_in_force.unwrap_or(DigitalXTimeInForce::Gtc),
        DigitalXOrderType::Market => {
            let chosen = req.time_in_force.unwrap_or(DigitalXTimeInForce::Ioc);
            if chosen != DigitalXTimeInForce::Ioc {
                return Err(invalid_req("digitalx_market_requires_ioc"));
            }
            chosen
        }
        DigitalXOrderType::Best => {
            let Some(chosen) = req.time_in_force else {
                return Err(invalid_req("digitalx_best_requires_time_in_force"));
            };
            let Some(nth) = req.best_nth else {
                return Err(invalid_req("digitalx_best_requires_best_nth"));
            };
            if !(1..=5).contains(&nth) {
                return Err(invalid_req("digitalx_best_nth_out_of_range"));
            }
            chosen
        }
    };
    if req.order_type != DigitalXOrderType::Best && req.best_nth.is_some() {
        return Err(invalid_req("digitalx_best_nth_requires_best_order"));
    }
    Ok(tif)
}

fn validate_price_and_notional(
    req: &DigitalXNewOrderRequest,
    quote_buy: bool,
) -> Result<(Option<String>, Decimal), DigitalXOrderError> {
    match req.order_type {
        DigitalXOrderType::Limit => {
            let Some(price) = req.price else {
                return Err(invalid_req("digitalx_limit_requires_price"));
            };
            if price <= Decimal::ZERO {
                return Err(invalid_req("digitalx_non_positive_price"));
            }
            let notional = req
                .amount
                .checked_mul(price)
                .ok_or_else(|| invalid_req("digitalx_notional_overflow"))?;
            Ok((Some(price.normalize().to_string()), notional))
        }
        DigitalXOrderType::Market | DigitalXOrderType::Best => {
            if req.price.is_some() {
                return Err(invalid_req("digitalx_market_best_must_omit_price"));
            }
            if quote_buy {
                Ok((None, req.amount))
            } else {
                let ref_px = req
                    .reference_price
                    .filter(|p| *p > Decimal::ZERO)
                    .ok_or_else(|| invalid_req("digitalx_sell_requires_reference_price"))?;
                let notional = req
                    .amount
                    .checked_mul(ref_px)
                    .ok_or_else(|| invalid_req("digitalx_notional_overflow"))?;
                Ok((None, notional))
            }
        }
    }
}

/// Computes canonical SHA-256 fingerprint for a DigitalX order request.
pub fn digitalx_order_fingerprint(
    intent_key: &IntentKey,
    request: &DigitalXNewOrderRequest,
) -> Result<PayloadFingerprint, DigitalXOrderError> {
    intent_key
        .validate()
        .map_err(|_| invalid_req("invalid_intent_key"))?;
    let v = validate_new_order(request, intent_key)?;
    let mut h = Sha256::new();
    hash_part(&mut h, "digitalx_order_v1");
    hash_part(&mut h, &intent_key.account_id);
    hash_part(&mut h, &v.native_symbol);
    hash_part(&mut h, request.side.as_wire_str());
    hash_part(&mut h, request.order_type.as_wire_str());
    hash_part(&mut h, v.tif.as_wire_str());
    hash_part(&mut h, &v.amount_wire);
    hash_part(&mut h, v.price_wire.as_deref().unwrap_or(""));
    hash_part(
        &mut h,
        &request.best_nth.map_or_else(String::new, |n| n.to_string()),
    );
    hash_part(&mut h, request.stp.map_or("", DigitalXStp::as_wire_str));
    hash_part(
        &mut h,
        request
            .price_protection
            .map_or("", |b| if b { "true" } else { "false" }),
    );
    hash_part(
        &mut h,
        &request
            .price_protection_percent
            .map_or_else(String::new, |n| n.to_string()),
    );
    hash_part(&mut h, &v.client_order_id);
    PayloadFingerprint::parse_hex(hex::encode(h.finalize()))
        .map_err(|_| invalid_req("digitalx_fingerprint_failed"))
}

/// Computes canonical SHA-256 fingerprint for a DigitalX cancel request.
pub fn digitalx_cancel_fingerprint(
    intent_key: &IntentKey,
    request: &DigitalXCancelOrderRequest,
) -> Result<PayloadFingerprint, DigitalXOrderError> {
    intent_key
        .validate()
        .map_err(|_| invalid_req("invalid_intent_key"))?;
    request
        .original_intent_key
        .validate()
        .map_err(|_| invalid_req("invalid_original_intent_key"))?;
    let native = digitalx_to_native_symbol(&request.symbol)
        .map_err(|_| invalid_req("digitalx_invalid_symbol"))?;
    if !is_safe_identifier(&request.order_id) {
        return Err(invalid_req("digitalx_invalid_order_id"));
    }
    let mut h = Sha256::new();
    hash_part(&mut h, "digitalx_cancel_v1");
    hash_part(&mut h, &intent_key.account_id);
    hash_part(&mut h, &native);
    hash_part(&mut h, &request.order_id);
    hash_part(&mut h, &request.original_intent_key.client_order_id());
    PayloadFingerprint::parse_hex(hex::encode(h.finalize()))
        .map_err(|_| invalid_req("digitalx_fingerprint_failed"))
}

pub(crate) fn authorize_digitalx_write(
    guard: &DigitalXWriteGuard<'_>,
    canonical_symbol: &str,
    expected_side: Option<OrderSide>,
    notional: Decimal,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<(), DigitalXOrderError> {
    guard
        .intent_key
        .validate()
        .map_err(|_| invalid_req("invalid_intent_key"))?;
    if !is_clean_text(guard.request_id) {
        return Err(invalid_req("invalid_request_id"));
    }
    if guard.intent_key.instrument_id != canonical_symbol {
        return Err(invalid_req("digitalx_intent_symbol_mismatch"));
    }
    if expected_side.is_some_and(|s| guard.intent_key.side != s) {
        return Err(invalid_req("digitalx_intent_side_mismatch"));
    }
    let p = guard.policy;
    if p.mode == Mode::Live {
        return Err(policy_rej("digitalx_live_mode_forbidden"));
    }
    if p.account_id != guard.intent_key.account_id {
        return Err(policy_rej("policy_account_mismatch"));
    }
    if p.revoked || !p.allow_orders || p.dry_run {
        return Err(policy_rej("policy_orders_disabled"));
    }
    if p.generation == 0 {
        return Err(policy_rej("policy_invalid_generation"));
    }
    if now.utc() >= p.expires_at.utc() {
        return Err(policy_rej("policy_expired"));
    }
    if notional > p.max_notional {
        return Err(policy_rej("policy_notional_exceeded"));
    }
    let a = guard.approval;
    if a.intent_key != *guard.intent_key
        || a.fingerprint != *fingerprint
        || a.generation != p.generation
        || !is_clean_text(&a.approval_ref)
        || a.approved_at.utc() > now.utc()
    {
        return Err(DigitalXOrderError::ApprovalRejected {
            reason: "approval_verification_failed".to_owned(),
        });
    }
    Ok(())
}

fn hash_part(h: &mut Sha256, val: &str) {
    h.update(val.len().to_string().as_bytes());
    h.update(b":");
    h.update(val.as_bytes());
    h.update(b"|");
}

fn policy_rej(reason: &str) -> DigitalXOrderError {
    DigitalXOrderError::PolicyRejected {
        reason: reason.to_owned(),
    }
}
