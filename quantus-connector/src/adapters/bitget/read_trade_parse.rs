//! Strict parsers for Bitget V2/V3 fills and paginated conditional TP/SL algo snapshots.
use qb_types::{time::UtcInstant, Currency, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bitget::{
        errors::{sanitize_bitget_text, BitgetEnvelope},
        read_order_parse::parse_side,
        read_parse::{
            first_data_object, parse_non_negative_decimal_or_zero, parse_optional_i64,
            parse_optional_positive_price, parse_value_decimal, required_non_empty,
        },
        types::{
            bitget_format_plain_decimal, uta_category, BitgetAlgoOrderSnapshot, BitgetPlanType,
            BitgetTradeFill, ParsedBitgetSymbol,
        },
    },
    core::Product,
    page::Page,
};

pub(crate) fn parse_my_trades_v2_page(
    env: &BitgetEnvelope,
    product: Product,
    parsed: &ParsedBitgetSymbol,
    page_limit: usize,
    observed_at: UtcInstant,
) -> Observed<Page<BitgetTradeFill>> {
    let (rows, end_id_opt) = match product {
        Product::Spot => (env.data.as_array(), None),
        Product::Linear => match &env.data {
            Value::Null => {
                return Observed::Known(Page {
                    items: Vec::new(),
                    end: true,
                    next_cursor: None,
                    observed_at,
                });
            }
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_) => {
                let page_obj = first_data_object(&env.data);
                let list = page_obj
                    .and_then(|obj| obj.get("fillList"))
                    .and_then(Value::as_array);
                let end_id = page_obj
                    .and_then(|obj| obj.get("endId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (list, end_id)
            }
        },
        Product::Future | Product::Option => (None, None),
    };
    let Some(items) = rows else {
        return Observed::Unknown {
            reason: "bitget_fills_missing_list".to_owned(),
        };
    };
    let Ok(quote_ccy) = Currency::new(&parsed.quote) else {
        return Observed::Unknown {
            reason: "bitget_fills_invalid_currency".to_owned(),
        };
    };
    let mut out = Vec::with_capacity(items.len());
    for row in items {
        let Some(obj) = row.as_object() else {
            return Observed::Unknown {
                reason: "bitget_fill_non_object".to_owned(),
            };
        };
        match parse_fill_v2(obj, product, &parsed.canonical, &quote_ccy) {
            Ok(fill) => out.push(fill),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    let next_cursor = if items.len() < page_limit {
        None
    } else {
        let cur = match product {
            Product::Spot => out.last().map(|f| f.trade_id.clone()),
            Product::Linear => end_id_opt,
            Product::Future | Product::Option => None,
        };
        let Some(token) = cur.filter(|s| !s.is_empty()) else {
            return Observed::Unknown {
                reason: "bitget_fills_incomplete_pagination".to_owned(),
            };
        };
        Some(token)
    };
    Observed::Known(Page {
        items: out,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_fill_v2(
    obj: &Map<String, Value>,
    product: Product,
    canonical_symbol: &str,
    quote_ccy: &Currency,
) -> Result<BitgetTradeFill, String> {
    let trade_id = required_non_empty(obj, "tradeId", "bitget_fill_missing_trade_id")?;
    let order_id = required_non_empty(obj, "orderId", "bitget_fill_missing_order_id")?;
    let side = parse_side(obj.get("side"))?;
    let (price_key, qty_key) = match product {
        Product::Spot => ("priceAvg", "size"),
        Product::Linear => ("price", "baseVolume"),
        Product::Future | Product::Option => return Err("unsupported_bitget_product".to_owned()),
    };
    let price_dec = parse_value_decimal(obj.get(price_key))
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "bitget_fill_invalid_price".to_owned())?;
    let qty_dec = parse_value_decimal(obj.get(qty_key))
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "bitget_fill_invalid_qty".to_owned())?;
    let price = Price::parse(&bitget_format_plain_decimal(price_dec), quote_ccy.clone())
        .map_err(|_| "bitget_fill_invalid_price".to_owned())?;
    let qty = Qty::parse(&bitget_format_plain_decimal(qty_dec))
        .map_err(|_| "bitget_fill_invalid_qty".to_owned())?;
    let fee_obj = match (product, obj.get("feeDetail")) {
        (Product::Linear, Some(Value::Array(arr))) => arr.first().and_then(Value::as_object),
        (_, Some(Value::Object(m))) => Some(m),
        _ => None,
    };
    let fee = parse_fee(fee_obj, "totalFee")?;
    let fee_asset = fee_obj
        .and_then(|f| f.get("feeCoin"))
        .and_then(Value::as_str)
        .map(|s| sanitize_bitget_text(s, 24))
        .unwrap_or_default();
    let timestamp_ms = parse_optional_i64(obj.get("cTime")).unwrap_or(0);
    Ok(BitgetTradeFill {
        trade_id,
        order_id,
        symbol: canonical_symbol.to_owned(),
        side,
        price,
        qty,
        fee,
        fee_asset,
        timestamp_ms,
    })
}

pub(crate) fn parse_my_trades_v3_page(
    env: &BitgetEnvelope,
    product: Product,
    parsed: &ParsedBitgetSymbol,
    page_limit: usize,
    observed_at: UtcInstant,
) -> Observed<Page<BitgetTradeFill>> {
    let Ok(expected_cat) = uta_category(product) else {
        return Observed::Unknown {
            reason: "unsupported_bitget_product".to_owned(),
        };
    };
    let Some(page_obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_uta_fills_missing_list".to_owned(),
        };
    };
    let Some(items) = page_obj.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bitget_uta_fills_missing_list".to_owned(),
        };
    };
    let Ok(quote_ccy) = Currency::new(&parsed.quote) else {
        return Observed::Unknown {
            reason: "bitget_fills_invalid_currency".to_owned(),
        };
    };
    let mut out = Vec::new();
    for row in items {
        let Some(obj) = row.as_object() else {
            return Observed::Unknown {
                reason: "bitget_fill_non_object".to_owned(),
            };
        };
        if let Some(cat_val) = obj.get("category") {
            if cat_val.as_str() != Some(expected_cat) {
                return Observed::Unknown {
                    reason: "bitget_uta_fill_category_mismatch".to_owned(),
                };
            }
        }
        // UTA v3 fills endpoint has no symbol filter parameter -> filter client-side.
        if obj.get("symbol").and_then(Value::as_str) != Some(parsed.native.as_str()) {
            continue;
        }
        match parse_fill_v3(obj, &parsed.canonical, &quote_ccy) {
            Ok(fill) => out.push(fill),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    // Check raw row count before client-side symbol filtering so non-matching fills trigger pagination.
    let next_cursor = if items.len() < page_limit {
        None
    } else {
        let Some(cursor) = page_obj
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Observed::Unknown {
                reason: "bitget_uta_fills_incomplete_pagination".to_owned(),
            };
        };
        Some(cursor.to_owned())
    };
    Observed::Known(Page {
        items: out,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_fill_v3(
    obj: &Map<String, Value>,
    canonical_symbol: &str,
    quote_ccy: &Currency,
) -> Result<BitgetTradeFill, String> {
    let trade_id = required_non_empty(obj, "execId", "bitget_fill_missing_trade_id")?;
    let order_id = required_non_empty(obj, "orderId", "bitget_fill_missing_order_id")?;
    let side = parse_side(obj.get("side"))?;
    let price_dec = parse_value_decimal(obj.get("execPrice"))
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "bitget_fill_invalid_price".to_owned())?;
    let qty_dec = parse_value_decimal(obj.get("execQty"))
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "bitget_fill_invalid_qty".to_owned())?;
    let price = Price::parse(&bitget_format_plain_decimal(price_dec), quote_ccy.clone())
        .map_err(|_| "bitget_fill_invalid_price".to_owned())?;
    let qty = Qty::parse(&bitget_format_plain_decimal(qty_dec))
        .map_err(|_| "bitget_fill_invalid_qty".to_owned())?;
    let fee_obj = obj
        .get("feeDetail")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object);
    let fee = parse_fee(fee_obj, "fee")?;
    let fee_asset = fee_obj
        .and_then(|f| f.get("feeCoin"))
        .and_then(Value::as_str)
        .map(|s| sanitize_bitget_text(s, 24))
        .unwrap_or_default();
    let timestamp_ms = parse_optional_i64(obj.get("createdTime")).unwrap_or(0);
    Ok(BitgetTradeFill {
        trade_id,
        order_id,
        symbol: canonical_symbol.to_owned(),
        side,
        price,
        qty,
        fee,
        fee_asset,
        timestamp_ms,
    })
}

/// A missing or blank fee is zero; a present but malformed fee is an error, never zero.
fn parse_fee(fee_obj: Option<&Map<String, Value>>, key: &str) -> Result<Decimal, String> {
    match fee_obj.and_then(|fee| fee.get(key)) {
        None | Some(Value::Null) => Ok(Decimal::ZERO),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(Decimal::ZERO),
        raw => parse_value_decimal(raw)
            .map(|fee| fee.normalize())
            .ok_or_else(|| "bitget_fill_invalid_fee".to_owned()),
    }
}

pub(crate) fn parse_algo_orders_page(
    env: &BitgetEnvelope,
    parsed: &ParsedBitgetSymbol,
    observed_at: UtcInstant,
) -> Observed<Page<BitgetAlgoOrderSnapshot>> {
    let Some(page_obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_tpsl_malformed_snapshot".to_owned(),
        };
    };
    let Some(rows) = page_obj.get("entrustedList").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bitget_tpsl_malformed_snapshot".to_owned(),
        };
    };
    let Ok(quote_ccy) = Currency::new(&parsed.quote) else {
        return Observed::Unknown {
            reason: "bitget_tpsl_invalid_currency".to_owned(),
        };
    };
    let mut items = Vec::new();
    for row in rows {
        match parse_single_algo_row(row, &parsed.canonical, &quote_ccy, observed_at) {
            Ok(Some(item)) => items.push(item),
            Ok(None) => {}
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    let next_cursor = match extract_algo_cursor(page_obj, rows.len()) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_single_algo_row(
    row: &Value,
    canonical_symbol: &str,
    quote_ccy: &Currency,
    observed_at: UtcInstant,
) -> Result<Option<BitgetAlgoOrderSnapshot>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bitget_tpsl_row_non_object".to_owned())?;
    let Some(plan_type) = obj
        .get("planType")
        .and_then(Value::as_str)
        .and_then(BitgetPlanType::parse_wire)
    else {
        return Ok(None);
    };
    let algo_id = required_non_empty(obj, "orderId", "bitget_tpsl_missing_id")?;
    let client_oid = obj
        .get("clientOid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let trigger = parse_optional_positive_price(obj.get("triggerPrice"), quote_ccy)?;
    let qty_dec = parse_non_negative_decimal_or_zero(obj.get("size"))
        .map_err(|()| "bitget_tpsl_invalid_size".to_owned())?;
    let qty = Qty::parse(&bitget_format_plain_decimal(qty_dec))
        .map_err(|_| "bitget_tpsl_invalid_size".to_owned())?;
    let state = obj
        .get("planStatus")
        .and_then(Value::as_str)
        .map(|s| sanitize_bitget_text(s, 32))
        .unwrap_or_default();
    let (tp_trigger, sl_trigger) = if plan_type.is_take_profit() {
        (trigger, None)
    } else {
        (None, trigger)
    };
    Ok(Some(BitgetAlgoOrderSnapshot {
        algo_id,
        client_oid,
        symbol: canonical_symbol.to_owned(),
        plan_type,
        tp_trigger,
        sl_trigger,
        qty,
        state,
        reduce_only: true,
        observed_at,
    }))
}

fn extract_algo_cursor(
    page_obj: &Map<String, Value>,
    count: usize,
) -> Result<Option<String>, String> {
    if count < 100 {
        return Ok(None);
    }
    page_obj
        .get("endId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| "bitget_tpsl_incomplete_pagination".to_owned())
}

pub(crate) fn verify_uta_category(
    obj: &Map<String, Value>,
    product: Product,
    required: bool,
) -> Result<(), String> {
    let expected = uta_category(product).map_err(|_| "unsupported_bitget_product".to_owned())?;
    match obj.get("category") {
        Some(v) if v.as_str() == Some(expected) => Ok(()),
        Some(_) => Err("bitget_uta_order_category_mismatch".to_owned()),
        None if required => Err("bitget_uta_order_missing_category".to_owned()),
        None => Ok(()),
    }
}
