//! Private account, order, and trade parsers for Korbit v2 (`partiallyFilledCanceled` rule).
use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Currency, Money};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        korbit::parse::korbit_row_symbol_matches,
        krw_common::{
            json::KrwJson,
            order::{KrwMyTrade, KrwOrderSnapshot},
            v1_parse::opt_dec,
            KrwBalanceSnapshot, KrwVenue,
        },
    },
    core::{AssetBalance, AvailableBalanceSemantics, Market, Product},
    order::{OrderSide, OrderType},
};

pub(crate) fn parse_korbit_balances(
    data: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwBalanceSnapshot, String> {
    let rows = data
        .as_array()
        .ok_or_else(|| "balances_not_array".to_owned())?;
    let mut entries = Vec::with_capacity(rows.len());
    let mut seen = BTreeSet::new();
    for row in rows {
        let code = row
            .get("currency")
            .and_then(KrwJson::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing_balance_currency".to_owned())?
            .to_ascii_uppercase();
        if !seen.insert(code.clone()) {
            return Err("duplicate_balance_currency".to_owned());
        }
        let free = opt_dec(row.get("available"), "invalid_balance_available")?
            .ok_or_else(|| "missing_balance_available".to_owned())?;
        let trade_use =
            opt_dec(row.get("tradeInUse"), "invalid_balance_trade_in_use")?.unwrap_or_default();
        let withdraw_use = opt_dec(
            row.get("withdrawalInUse"),
            "invalid_balance_withdrawal_in_use",
        )?
        .unwrap_or_default();
        let locked = trade_use
            .checked_add(withdraw_use)
            .ok_or_else(|| "balance_locked_overflow".to_owned())?;
        if [free, trade_use, withdraw_use]
            .iter()
            .any(|v| *v < Decimal::ZERO)
        {
            return Err("negative_balance".to_owned());
        }
        let asset = Currency::new(code).map_err(|_| "invalid_currency".to_owned())?;
        let free_money = Money::parse(&free.normalize().to_string(), asset.clone())
            .map_err(|_| "invalid_balance_money".to_owned())?;
        let locked_money = Money::parse(&locked.normalize().to_string(), asset.clone())
            .map_err(|_| "invalid_balance_money".to_owned())?;
        entries.push(AssetBalance {
            asset,
            free: free_money,
            locked: locked_money,
        });
    }
    Ok(KrwBalanceSnapshot {
        provider: KrwVenue::Korbit,
        market: Market::Crypto,
        product: Product::Spot,
        entries,
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

/// Parses a Korbit v2 order object, applying the exact `partiallyFilledCanceled` status rule
/// when `status == "filled"` with `executed < target`.
pub(crate) fn parse_korbit_order(
    symbol: &str,
    row: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwOrderSnapshot, String> {
    if !korbit_row_symbol_matches(row, symbol) {
        return Err("order_symbol_mismatch".to_owned());
    }
    let raw_side = row.get("side").and_then(KrwJson::as_str).unwrap_or("");
    let raw_type = row.get("orderType").and_then(KrwJson::as_str).unwrap_or("");
    let quote_buy = raw_side.eq_ignore_ascii_case("buy") && matches!(raw_type, "market" | "best");
    let amount = if quote_buy {
        None
    } else {
        Some(
            opt_dec(row.get("qty"), "invalid_order_qty")?
                .filter(|qty| *qty > Decimal::ZERO)
                .ok_or_else(|| "invalid_order_qty".to_owned())?,
        )
    };
    let budget = if quote_buy {
        opt_dec(row.get("amt"), "invalid_order_amt")?
    } else {
        None
    };
    let cost = opt_dec(row.get("filledAmt"), "invalid_order_filled_amt")?;
    let price = opt_dec(row.get("price"), "invalid_order_price")?;
    let raw_status = row.get("status").and_then(KrwJson::as_str).unwrap_or("");
    let filled = parse_filled_qty(row, raw_status, amount)?;
    let (target, executed) = if quote_buy {
        (budget, cost)
    } else {
        (amount, Some(filled))
    };
    let status = normalize_korbit_status(raw_status, target, executed, filled);
    let remaining = compute_korbit_remaining(&status, amount, filled);
    let side = if raw_side.eq_ignore_ascii_case("buy") {
        Some(OrderSide::Buy)
    } else if raw_side.eq_ignore_ascii_case("sell") {
        Some(OrderSide::Sell)
    } else {
        None
    };
    let order_type = if raw_type.eq_ignore_ascii_case("limit") {
        Some(OrderType::Limit)
    } else if matches!(raw_type, "market" | "best") {
        Some(OrderType::Market)
    } else {
        None
    };
    Ok(KrwOrderSnapshot {
        id: row
            .get("orderId")
            .and_then(KrwJson::as_scalar_str)
            .unwrap_or("")
            .to_owned(),
        client_order_id: row
            .get("clientOrderId")
            .and_then(KrwJson::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        symbol: symbol.to_owned(),
        side,
        order_type,
        amount,
        amount_quote: budget,
        price,
        filled,
        remaining,
        cost,
        status,
        timestamp_ms: row.get("createdAt").and_then(KrwJson::as_i64).unwrap_or(0),
        trades: Vec::new(),
        observed_at,
    })
}

/// Missing fills mean zero only for an order that has not started filling. On a finished order
/// they would otherwise turn an executed order into a full cancellation.
fn parse_filled_qty(
    row: &KrwJson,
    raw_status: &str,
    amount: Option<Decimal>,
) -> Result<Decimal, String> {
    let filled = match opt_dec(row.get("filledQty"), "invalid_order_filled_qty")? {
        Some(filled) => filled,
        None if matches!(raw_status, "pending" | "open" | "unfilled") => Decimal::ZERO,
        None => return Err("missing_order_filled_qty".to_owned()),
    };
    if filled < Decimal::ZERO || amount.is_some_and(|qty| filled > qty) {
        return Err("order_filled_qty_out_of_bounds".to_owned());
    }
    Ok(filled)
}

pub(crate) fn parse_korbit_my_trade(symbol: &str, row: &KrwJson) -> Result<KrwMyTrade, String> {
    if !korbit_row_symbol_matches(row, symbol) {
        return Err("my_trade_symbol_mismatch".to_owned());
    }
    let positive = |key: &str, err: &str| {
        opt_dec(row.get(key), err)?
            .filter(|value| *value > Decimal::ZERO)
            .ok_or_else(|| err.to_owned())
    };
    let raw_side = row.get("side").and_then(KrwJson::as_str).unwrap_or("");
    let side = if raw_side.eq_ignore_ascii_case("buy") {
        Some(OrderSide::Buy)
    } else if raw_side.eq_ignore_ascii_case("sell") {
        Some(OrderSide::Sell)
    } else {
        None
    };
    Ok(KrwMyTrade {
        id: row
            .get("tradeId")
            .and_then(KrwJson::as_scalar_str)
            .unwrap_or("")
            .to_owned(),
        order_id: row
            .get("orderId")
            .and_then(KrwJson::as_scalar_str)
            .unwrap_or("")
            .to_owned(),
        symbol: symbol.to_owned(),
        side,
        price: positive("price", "invalid_my_trade_price")?,
        amount: positive("qty", "invalid_my_trade_qty")?,
        funds: None,
        fee: opt_dec(row.get("feeQty"), "invalid_my_trade_fee")?.unwrap_or_default(),
        fee_asset: row
            .get("feeCurrency")
            .and_then(KrwJson::as_str)
            .unwrap_or("")
            .to_owned(),
        timestamp_ms: row.get("tradedAt").and_then(KrwJson::as_i64).unwrap_or(0),
    })
}

fn normalize_korbit_status(
    raw: &str,
    target: Option<Decimal>,
    executed: Option<Decimal>,
    filled: Decimal,
) -> String {
    if raw == "filled" {
        if let (Some(tgt), Some(exec)) = (target, executed) {
            if exec < tgt {
                return if filled > Decimal::ZERO {
                    "partiallyFilledCanceled".to_owned()
                } else {
                    "canceled".to_owned()
                };
            }
        }
    }
    raw.to_owned()
}

fn compute_korbit_remaining(
    status: &str,
    amount: Option<Decimal>,
    filled: Decimal,
) -> Option<Decimal> {
    if matches!(
        status,
        "filled" | "canceled" | "partiallyFilledCanceled" | "expired"
    ) {
        Some(Decimal::ZERO)
    } else {
        amount.map(|a| {
            a.checked_sub(filled)
                .unwrap_or(Decimal::ZERO)
                .max(Decimal::ZERO)
        })
    }
}
