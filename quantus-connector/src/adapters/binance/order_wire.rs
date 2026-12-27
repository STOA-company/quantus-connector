//! Binance order, cancel, and algoOrder wire serialization and post-serialization re-verification.
use crate::{
    adapters::binance::{
        order::{
            BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest,
            BinanceNewOrderRequest, BinanceOrderSize,
        },
        order_fingerprint::map_connector_error,
        order_outcomes::BinanceOrderError,
        read::product_path,
        read_orders::{LINEAR_ORDER_PATH, SPOT_ORDER_PATH},
        read_types::BinanceWorkingType,
        types::{binance_is_valid_client_id, format_plain_decimal, ParsedBinanceSymbol},
    },
    core::Scope,
    order::{OrderType, TimeInForce},
};

pub(crate) const LINEAR_ALGO_ORDER_PATH: &str = "/fapi/v1/algoOrder";

pub(crate) struct PreparedNewOrderWire {
    pub(crate) path: &'static str,
    pub(crate) params: Vec<(String, String)>,
    pub(crate) expected_native: String,
    pub(crate) expected_client_order_id: String,
    pub(crate) expects_quote_budget: bool,
}

pub(crate) struct PreparedCancelWire {
    pub(crate) path: &'static str,
    pub(crate) params: Vec<(String, String)>,
    pub(crate) expected_native: String,
    pub(crate) expected_order_id: String,
}

pub(crate) struct PreparedAlgoExitWire {
    pub(crate) path: &'static str,
    pub(crate) params: Vec<(String, String)>,
    pub(crate) expected_native: String,
    pub(crate) expected_client_algo_id: String,
    pub(crate) expected_exit_type: &'static str,
}

pub(crate) struct PreparedCancelAlgoWire {
    pub(crate) path: &'static str,
    pub(crate) params: Vec<(String, String)>,
    pub(crate) expected_algo_id: String,
}

pub(crate) fn serialize_and_verify_new_order(
    scope: &Scope,
    parsed: &ParsedBinanceSymbol,
    request: &BinanceNewOrderRequest,
    effective_client_id: &str,
) -> Result<PreparedNewOrderWire, BinanceOrderError> {
    let path = product_path(scope.product, SPOT_ORDER_PATH, LINEAR_ORDER_PATH)
        .map_err(map_connector_error)?;
    let mut params = vec![
        ("symbol".to_owned(), parsed.native.clone()),
        ("side".to_owned(), request.side.as_wire_str().to_owned()),
        (
            "type".to_owned(),
            request.order_type.as_wire_str().to_owned(),
        ),
    ];
    let expects_quote_budget = match request.size {
        BinanceOrderSize::QuoteBudget(budget) => {
            params.push(("quoteOrderQty".to_owned(), format_plain_decimal(budget)));
            true
        }
        BinanceOrderSize::BaseQuantity(qty) | BinanceOrderSize::Contracts(qty) => {
            params.push(("quantity".to_owned(), format_plain_decimal(qty)));
            false
        }
    };
    if request.order_type == OrderType::Limit {
        let px = request.price.ok_or_else(|| {
            BinanceOrderError::pre_send_rejected("binance_limit_order_requires_price")
        })?;
        let tif = match request.time_in_force.unwrap_or(TimeInForce::Gtc) {
            TimeInForce::Gtc => "GTC",
            TimeInForce::Ioc => "IOC",
            TimeInForce::Fok => "FOK",
            TimeInForce::Day => {
                return Err(BinanceOrderError::pre_send_rejected(
                    "binance_unsupported_time_in_force",
                ));
            }
        };
        params.push(("price".to_owned(), format_plain_decimal(px)));
        params.push(("timeInForce".to_owned(), tif.to_owned()));
    }
    if request.reduce_only {
        params.push(("reduceOnly".to_owned(), "true".to_owned()));
    }
    if let Some(pos_side) = request.position_side {
        params.push(("positionSide".to_owned(), pos_side.as_wire_str().to_owned()));
    }
    params.push((
        "newClientOrderId".to_owned(),
        effective_client_id.to_owned(),
    ));
    let prepared = PreparedNewOrderWire {
        path,
        params,
        expected_native: parsed.native.clone(),
        expected_client_order_id: effective_client_id.to_owned(),
        expects_quote_budget,
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

/// Post-serialization invariant check: strictly forbids `quantity` + `quoteOrderQty` coexistence
/// and guarantees `market_reference_price` never leaks onto the wire.
pub(crate) fn verify_new_order_wire(
    prepared: &PreparedNewOrderWire,
) -> Result<(), BinanceOrderError> {
    if find_param(&prepared.params, "symbol") != Some(prepared.expected_native.as_str()) {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_order_wire_symbol_mismatch",
        ));
    }
    let has_qty = find_param(&prepared.params, "quantity").is_some();
    let has_quote = find_param(&prepared.params, "quoteOrderQty").is_some();
    if has_qty == has_quote {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_order_wire_quantity_unit_conflict",
        ));
    }
    if has_quote != prepared.expects_quote_budget {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_order_wire_quantity_unit_mismatch",
        ));
    }
    if find_param(&prepared.params, "market_reference_price").is_some()
        || find_param(&prepared.params, "marketReferencePrice").is_some()
    {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_order_wire_forbids_reference_price",
        ));
    }
    match find_param(&prepared.params, "newClientOrderId") {
        Some(cid)
            if cid == prepared.expected_client_order_id && binance_is_valid_client_id(cid) => {}
        _ => {
            return Err(BinanceOrderError::pre_send_rejected(
                "binance_order_wire_client_id_mismatch",
            ));
        }
    }
    Ok(())
}

pub(crate) fn serialize_and_verify_cancel_order(
    scope: &Scope,
    parsed: &ParsedBinanceSymbol,
    request: &BinanceCancelOrderRequest,
) -> Result<PreparedCancelWire, BinanceOrderError> {
    let path = product_path(scope.product, SPOT_ORDER_PATH, LINEAR_ORDER_PATH)
        .map_err(map_connector_error)?;
    let mut params = vec![
        ("symbol".to_owned(), parsed.native.clone()),
        ("orderId".to_owned(), request.order_id.clone()),
    ];
    if let Some(cid) = &request.orig_client_order_id {
        params.push(("origClientOrderId".to_owned(), cid.clone()));
    }
    let prepared = PreparedCancelWire {
        path,
        params,
        expected_native: parsed.native.clone(),
        expected_order_id: request.order_id.clone(),
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedCancelWire,
) -> Result<(), BinanceOrderError> {
    if find_param(&prepared.params, "symbol") != Some(prepared.expected_native.as_str()) {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_wire_symbol_mismatch",
        ));
    }
    if find_param(&prepared.params, "orderId") != Some(prepared.expected_order_id.as_str()) {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_wire_order_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn serialize_and_verify_attached_exit(
    parsed: &ParsedBinanceSymbol,
    request: &BinanceAttachedExitRequest,
    effective_client_algo_id: &str,
) -> Result<PreparedAlgoExitWire, BinanceOrderError> {
    let working = request
        .working_type
        .unwrap_or(BinanceWorkingType::ContractPrice);
    let mut params = vec![
        ("symbol".to_owned(), parsed.native.clone()),
        ("algoType".to_owned(), "CONDITIONAL".to_owned()),
        ("side".to_owned(), request.side.as_wire_str().to_owned()),
        (
            "type".to_owned(),
            request.exit_kind.as_wire_str().to_owned(),
        ),
        (
            "quantity".to_owned(),
            format_plain_decimal(request.quantity),
        ),
        (
            "triggerPrice".to_owned(),
            format_plain_decimal(request.trigger_price),
        ),
        ("reduceOnly".to_owned(), "true".to_owned()),
        ("workingType".to_owned(), working.as_wire_str().to_owned()),
        (
            "clientAlgoId".to_owned(),
            effective_client_algo_id.to_owned(),
        ),
    ];
    if let Some(pos_side) = request.position_side {
        params.push(("positionSide".to_owned(), pos_side.as_wire_str().to_owned()));
    }
    let prepared = PreparedAlgoExitWire {
        path: LINEAR_ALGO_ORDER_PATH,
        params,
        expected_native: parsed.native.clone(),
        expected_client_algo_id: effective_client_algo_id.to_owned(),
        expected_exit_type: request.exit_kind.as_wire_str(),
    };
    verify_attached_exit_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_attached_exit_wire(
    prepared: &PreparedAlgoExitWire,
) -> Result<(), BinanceOrderError> {
    if prepared.path != LINEAR_ALGO_ORDER_PATH {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_algo_wire_invalid_path",
        ));
    }
    if find_param(&prepared.params, "symbol") != Some(prepared.expected_native.as_str())
        || find_param(&prepared.params, "algoType") != Some("CONDITIONAL")
        || find_param(&prepared.params, "type") != Some(prepared.expected_exit_type)
        || find_param(&prepared.params, "reduceOnly") != Some("true")
        || find_param(&prepared.params, "closePosition").is_some()
    {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_algo_wire_invariant_failed",
        ));
    }
    match find_param(&prepared.params, "clientAlgoId") {
        Some(cid) if cid == prepared.expected_client_algo_id && binance_is_valid_client_id(cid) => {
        }
        _ => {
            return Err(BinanceOrderError::pre_send_rejected(
                "binance_algo_wire_client_id_mismatch",
            ));
        }
    }
    Ok(())
}

pub(crate) fn serialize_and_verify_cancel_algo(
    request: &BinanceCancelAlgoOrderRequest,
) -> Result<PreparedCancelAlgoWire, BinanceOrderError> {
    let params = vec![("algoId".to_owned(), request.algo_id.clone())];
    let prepared = PreparedCancelAlgoWire {
        path: LINEAR_ALGO_ORDER_PATH,
        params,
        expected_algo_id: request.algo_id.clone(),
    };
    verify_cancel_algo_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_cancel_algo_wire(
    prepared: &PreparedCancelAlgoWire,
) -> Result<(), BinanceOrderError> {
    if prepared.path != LINEAR_ALGO_ORDER_PATH {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_algo_invalid_path",
        ));
    }
    if find_param(&prepared.params, "algoId") != Some(prepared.expected_algo_id.as_str()) {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_cancel_algo_wire_id_mismatch",
        ));
    }
    Ok(())
}

fn find_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}
