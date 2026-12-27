//! Strict parser for Binance `/api/v3/exchangeInfo` and `/fapi/v1/exchangeInfo` filter rules.
use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::binance::{
        read_parse_helpers::{
            parse_optional_non_negative_decimal, parse_optional_positive_decimal,
            required_non_empty_str,
        },
        types::BinanceExchangeRule,
    },
    core::Product,
};

struct ParsedSymbolFilters {
    tick_size: Option<Decimal>,
    step_size: Option<Decimal>,
    min_qty: Option<Decimal>,
    min_notional: Option<Decimal>,
}

pub(crate) fn parse_exchange_rules(
    payload: &Value,
    product: Product,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BinanceExchangeRule>> {
    match parse_exchange_rules_inner(payload, product, filter_native, observed_at) {
        Ok(rules) => Observed::Known(rules),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_exchange_rules_inner(
    payload: &Value,
    product: Product,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Result<Vec<BinanceExchangeRule>, String> {
    let rows = payload
        .as_object()
        .and_then(|obj| obj.get("symbols"))
        .and_then(Value::as_array)
        .ok_or_else(|| "binance_exchange_info_missing_symbols".to_owned())?;
    let mut rules = Vec::new();
    for row in rows {
        let rule = parse_single_exchange_rule(row, product, observed_at)?;
        if filter_native.is_none_or(|wanted| rule.native_symbol == wanted) {
            rules.push(rule);
        }
    }
    if filter_native.is_some() && rules.is_empty() {
        return Err("binance_exchange_rule_symbol_not_found".to_owned());
    }
    Ok(rules)
}

fn parse_single_exchange_rule(
    row: &Value,
    product: Product,
    observed_at: UtcInstant,
) -> Result<BinanceExchangeRule, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "binance_exchange_info_non_object_symbol".to_owned())?;
    let native = required_non_empty_str(obj, "symbol", "binance_exchange_info_missing_symbol")?;
    let base = required_non_empty_str(obj, "baseAsset", "binance_exchange_info_missing_base")?;
    let quote = required_non_empty_str(obj, "quoteAsset", "binance_exchange_info_missing_quote")?;
    let status = required_non_empty_str(obj, "status", "binance_exchange_info_missing_status")?;
    let filters = parse_symbol_filters(obj.get("filters"))?;
    let canonical = match product {
        Product::Spot => format!("{base}/{quote}"),
        Product::Linear => format!("{base}/{quote}:{quote}"),
        Product::Future | Product::Option => {
            return Err("unsupported_binance_product".to_owned());
        }
    };
    let quote_order_qty_allowed = obj
        .get("quoteOrderQtyMarketAllowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(BinanceExchangeRule {
        symbol: canonical,
        native_symbol: native.to_owned(),
        base_asset: base.to_owned(),
        quote_asset: quote.to_owned(),
        product,
        active: status == "TRADING",
        tick_size: filters.tick_size,
        step_size: filters.step_size,
        min_qty: filters.min_qty,
        min_notional: filters.min_notional,
        quote_order_qty_allowed,
        observed_at,
    })
}

fn parse_symbol_filters(raw: Option<&Value>) -> Result<ParsedSymbolFilters, String> {
    let filters = raw
        .and_then(Value::as_array)
        .ok_or_else(|| "binance_exchange_info_missing_filters".to_owned())?;
    let mut out = ParsedSymbolFilters {
        tick_size: None,
        step_size: None,
        min_qty: None,
        min_notional: None,
    };
    for filter in filters {
        let obj = filter
            .as_object()
            .ok_or_else(|| "binance_exchange_info_invalid_filter".to_owned())?;
        match obj.get("filterType").and_then(Value::as_str) {
            Some("PRICE_FILTER") => {
                out.tick_size = parse_optional_positive_decimal(obj.get("tickSize"), "tick_size")?;
            }
            Some("LOT_SIZE") => {
                out.step_size = parse_optional_positive_decimal(obj.get("stepSize"), "step_size")?;
                out.min_qty = parse_optional_non_negative_decimal(obj.get("minQty"), "min_qty")?;
            }
            Some("NOTIONAL") => {
                out.min_notional =
                    parse_optional_non_negative_decimal(obj.get("minNotional"), "min_notional")?;
            }
            Some("MIN_NOTIONAL") => {
                let val = obj.get("notional").or_else(|| obj.get("minNotional"));
                out.min_notional = parse_optional_non_negative_decimal(val, "min_notional")?;
            }
            _ => {}
        }
    }
    Ok(out)
}
