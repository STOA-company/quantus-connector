use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use super::{opt_dec, positive_dec, req_dec, row_market_matches};
use crate::{
    adapters::krw_common::{
        auth::parse_iso_to_unix_ms,
        json::KrwJson,
        order::{KrwMyTrade, KrwOrderSnapshot},
    },
    order::{OrderSide, OrderType},
};

/// Parses an Upbit v1 or Bithumb v1/v2 order object (accepting `uuid` or `order_id`,
/// `ord_type` or `order_type`). Never fabricates `side`/`order_type` when absent!
pub(crate) fn parse_v1_order(
    symbol: &str,
    row: &KrwJson,
    client_id_field: &str,
    observed_at: UtcInstant,
) -> Result<KrwOrderSnapshot, String> {
    if !row_market_matches(row, symbol) {
        return Err("order_market_mismatch".to_owned());
    }
    let ord_type_raw = row
        .get("ord_type")
        .or_else(|| row.get("order_type"))
        .and_then(KrwJson::as_str)
        .unwrap_or("");
    let side = match row.get("side").and_then(KrwJson::as_str) {
        Some("bid") => Some(OrderSide::Buy),
        Some("ask") => Some(OrderSide::Sell),
        Some(_) | None => None,
    };
    let order_type = match ord_type_raw {
        "" => None,
        "price" | "market" => Some(OrderType::Market),
        _ => Some(OrderType::Limit),
    };
    let quote_buy = ord_type_raw == "price";
    let price_raw = opt_dec(row.get("price"), "invalid_order_price")?;
    let price = if ord_type_raw == "limit" {
        price_raw
    } else {
        None
    };
    let amount = if quote_buy {
        None
    } else {
        Some(opt_dec(row.get("volume"), "invalid_order_volume")?.unwrap_or(Decimal::ZERO))
    };
    let amount_quote = if quote_buy { price_raw } else { None };
    let status = row
        .get("state")
        .and_then(KrwJson::as_str)
        .unwrap_or("")
        .to_owned();
    let venue = if client_id_field == "identifier" {
        "upbit"
    } else {
        "bithumb"
    };
    let (filled, remaining) = order_progress(row, venue, amount, &status)?;
    let id = row
        .get("uuid")
        .or_else(|| row.get("order_id"))
        .and_then(KrwJson::as_scalar_str)
        .unwrap_or("")
        .to_owned();
    let client_order_id = row
        .get(client_id_field)
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let timestamp_ms = row
        .get("created_at")
        .and_then(KrwJson::as_str)
        .and_then(parse_iso_to_unix_ms)
        .unwrap_or(0);
    let quote_asset = symbol.split_once('/').map_or("", |(_, q)| q);
    let trades = parse_v1_order_trades(&id, symbol, quote_asset, side, timestamp_ms, row)?;
    let cost = compute_executed_funds(row, &trades)?;
    Ok(KrwOrderSnapshot {
        id,
        client_order_id,
        symbol: symbol.to_owned(),
        side,
        order_type,
        amount,
        amount_quote,
        price,
        filled,
        remaining,
        cost,
        status,
        timestamp_ms,
        trades,
        observed_at,
    })
}

/// Returns `(filled, remaining)`; a finished order has nothing left open.
fn order_progress(
    row: &KrwJson,
    venue: &str,
    amount: Option<Decimal>,
    status: &str,
) -> Result<(Decimal, Option<Decimal>), String> {
    // Only absent or `null` means omitted; empty/blank strings like `""` or `"   "` must fail closed.
    let reported = match row.get("remaining_volume") {
        None | Some(KrwJson::Null) => None,
        Some(val) => Some(
            val.as_decimal()
                .ok_or_else(|| format!("invalid_{venue}_remaining_volume"))?,
        ),
    };
    let filled = order_filled(row, venue, amount, status, reported)?;
    if matches!(status, "done" | "cancel") {
        return Ok((filled, Some(Decimal::ZERO)));
    }
    Ok((filled, reported))
}

/// Reads `executed_volume` strictly: a missing, malformed, negative, or overfilled value is an error,
/// because reading it as zero would report an executed order as fully cancelled.
fn order_filled(
    row: &KrwJson,
    venue: &str,
    amount: Option<Decimal>,
    status: &str,
    remaining: Option<Decimal>,
) -> Result<Decimal, String> {
    let filled = req_dec(row, "executed_volume")?;
    if filled < Decimal::ZERO || amount.is_some_and(|qty| qty <= Decimal::ZERO || filled > qty) {
        return Err(format!("invalid_{venue}_executed_volume"));
    }
    let Some(qty) = amount else {
        return Ok(filled);
    };
    let left = qty
        .checked_sub(filled)
        .ok_or_else(|| format!("invalid_{venue}_volume"))?;
    // Self-trade prevention may shrink the reported remainder; it can never exceed what is left.
    let impossible_remaining = remaining.is_some_and(|rem| rem < Decimal::ZERO || rem > left);
    let upbit_state_mismatch = venue == "upbit"
        && ((status == "done" && !left.is_zero())
            || (matches!(status, "wait" | "watch") && (left.is_zero() || remaining != Some(left))));
    if impossible_remaining || upbit_state_mismatch {
        return Err(format!("{venue}_volume_mismatch"));
    }
    Ok(filled)
}

fn parse_v1_order_trades(
    order_id: &str,
    symbol: &str,
    quote_asset: &str,
    side: Option<OrderSide>,
    order_ts_ms: i64,
    row: &KrwJson,
) -> Result<Vec<KrwMyTrade>, String> {
    let raw_trades = match row.get("trades") {
        None | Some(KrwJson::Null) => return Ok(Vec::new()),
        Some(value) => value
            .as_array()
            .ok_or_else(|| "order_trades_not_array".to_owned())?,
    };
    let mut out = Vec::with_capacity(raw_trades.len());
    for tr in raw_trades {
        if !row_market_matches(tr, symbol) {
            return Err("order_trade_market_mismatch".to_owned());
        }
        let id = tr
            .get("uuid")
            .and_then(KrwJson::as_scalar_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "missing_order_trade_id".to_owned())?
            .to_owned();
        let price = positive_dec(tr, "price")?;
        let amount = positive_dec(tr, "volume")?;
        let funds = opt_dec(tr.get("funds"), "invalid_order_trade_funds")?;
        let ts = tr
            .get("created_at")
            .and_then(KrwJson::as_str)
            .and_then(parse_iso_to_unix_ms)
            .unwrap_or(order_ts_ms);
        out.push(KrwMyTrade {
            id,
            order_id: order_id.to_owned(),
            symbol: symbol.to_owned(),
            side,
            price,
            amount,
            funds,
            fee: Decimal::ZERO,
            fee_asset: quote_asset.to_owned(),
            timestamp_ms: ts,
        });
    }
    Ok(out)
}

fn compute_executed_funds(row: &KrwJson, trades: &[KrwMyTrade]) -> Result<Option<Decimal>, String> {
    if let Some(funds) = opt_dec(row.get("executed_funds"), "invalid_executed_funds")? {
        return Ok(Some(funds));
    }
    if trades.is_empty() {
        return Ok(None);
    }
    let mut sum = Decimal::ZERO;
    for tr in trades {
        let Some(funds) = tr.funds else {
            return Ok(None);
        };
        sum = sum
            .checked_add(funds)
            .ok_or_else(|| "executed_funds_overflow".to_owned())?;
    }
    Ok(Some(sum))
}
