//! Pre-send validation for Binance Linear attached exits, order cancels, and algo cancels.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        order::{
            BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest,
        },
        order_fingerprint::{binance_protection_client_algo_id, map_gate_error},
        order_outcomes::BinanceOrderError,
        order_validate::BinanceNotionalSummary,
        types::{binance_is_valid_client_id, format_plain_decimal, ParsedBinanceSymbol},
    },
    core::{is_safe_identifier, Product, Scope},
    order::{IntentKey, OrderSide},
};

pub(crate) fn resolve_client_algo_id(
    exit_intent_key: &IntentKey,
    request: &BinanceAttachedExitRequest,
) -> Result<String, BinanceOrderError> {
    match request.client_algo_id.as_deref() {
        Some(id) => {
            if !binance_is_valid_client_id(id) {
                return Err(BinanceOrderError::pre_send_rejected(
                    "invalid_binance_client_algo_id",
                ));
            }
            if id == request.parent_client_order_id {
                return Err(BinanceOrderError::pre_send_rejected(
                    "binance_algo_client_id_matches_parent",
                ));
            }
            Ok(id.to_owned())
        }
        None => Ok(binance_protection_client_algo_id(
            &request.parent_client_order_id,
            request.exit_kind,
            exit_intent_key,
        )),
    }
}

/// Validates Linear-only attached protective exit constraints and computes trigger notional.
pub(crate) fn validate_and_compute_exit_notional(
    scope: &Scope,
    exit_intent_key: &IntentKey,
    parsed: &ParsedBinanceSymbol,
    request: &BinanceAttachedExitRequest,
) -> Result<BinanceNotionalSummary, BinanceOrderError> {
    if scope.product != Product::Linear {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_requires_linear",
        ));
    }
    request
        .parent_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.parent_intent_key == exit_intent_key {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_requires_distinct_intent_key",
        ));
    }
    if request.parent_intent_key.account_id != scope.account_ref {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_account_mismatch",
        ));
    }
    if request.parent_intent_key.instrument_id != parsed.canonical {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_symbol_mismatch",
        ));
    }
    let expected_side = match request.parent_intent_key.side {
        OrderSide::Buy => OrderSide::Sell,
        OrderSide::Sell => OrderSide::Buy,
    };
    if request.side != expected_side {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_side_must_close_parent",
        ));
    }
    if !binance_is_valid_client_id(&request.parent_client_order_id) {
        return Err(BinanceOrderError::pre_send_rejected(
            "invalid_binance_parent_client_order_id",
        ));
    }
    if let Some(pid) = &request.parent_order_id {
        if !is_safe_identifier(pid) {
            return Err(BinanceOrderError::pre_send_rejected(
                "invalid_binance_parent_order_id",
            ));
        }
    }
    if request.quantity <= Decimal::ZERO {
        return Err(BinanceOrderError::pre_send_rejected(
            "non_positive_binance_exit_qty",
        ));
    }
    if request.trigger_price <= Decimal::ZERO {
        return Err(BinanceOrderError::pre_send_rejected(
            "non_positive_binance_trigger_price",
        ));
    }
    let notional = request
        .quantity
        .checked_mul(request.trigger_price)
        .ok_or_else(|| BinanceOrderError::pre_send_rejected("binance_exit_notional_overflow"))?;
    let currency = Currency::new(&parsed.quote)
        .map_err(|_| BinanceOrderError::pre_send_rejected("invalid_binance_quote_currency"))?;
    let requested_qty = Qty::parse(&format_plain_decimal(request.quantity))
        .map_err(|_| BinanceOrderError::pre_send_rejected("non_positive_binance_exit_qty"))?;
    Ok(BinanceNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
    })
}

pub(crate) fn validate_cancel_request_basics(
    scope: &Scope,
    cancel_intent_key: &IntentKey,
    request: &BinanceCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BinanceOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.original_intent_key == cancel_intent_key {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != scope.account_ref {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_account_mismatch",
        ));
    }
    if request.original_intent_key.instrument_id != canonical_symbol {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_symbol_mismatch",
        ));
    }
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
    Ok(())
}

pub(crate) fn validate_cancel_algo_request_basics(
    scope: &Scope,
    cancel_intent_key: &IntentKey,
    request: &BinanceCancelAlgoOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BinanceOrderError> {
    if scope.product != Product::Linear {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_algo_cancel_requires_linear",
        ));
    }
    request
        .original_exit_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.original_exit_intent_key == cancel_intent_key {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_algo_requires_distinct_intent_key",
        ));
    }
    if request.original_exit_intent_key.account_id != scope.account_ref {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_algo_account_mismatch",
        ));
    }
    if request.original_exit_intent_key.instrument_id != canonical_symbol {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_algo_symbol_mismatch",
        ));
    }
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
    Ok(())
}
