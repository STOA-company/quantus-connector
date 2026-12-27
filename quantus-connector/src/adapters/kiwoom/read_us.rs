//! Kiwoom read-only US quotes (`usa20100`/`usa20101`), cash (`ust21110`), and holdings (`ust21070`).
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed,
};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    adapters::kiwoom::{
        env::{resolve_us_venue, KiwoomUsVenue},
        http::KiwoomTransport,
        parse::{
            decimal_to_money, decimal_to_price, is_valid_us_symbol, parse_non_negative_decimal_str,
            parse_non_negative_signed_price, parse_optional_signed_price,
            parse_signed_magnitude_decimal, parse_whole_u64_field, required_str, u64_to_qty,
        },
        read::parse_optional_book_pair,
        types::{
            KiwoomPosition, KiwoomPositionsSnapshot, KiwoomQuoteSnapshot, KiwoomTradingStatus,
        },
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Instrument,
        Market, Product, Quote, Venue,
    },
};

const US_MRKCOND_PATH: &str = "/api/us/mrkcond";
const US_ACNT_PATH: &str = "/api/us/acnt";

pub(crate) async fn fetch_us_quote_snapshot<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomQuoteSnapshot>, ConnectorError> {
    if instrument.currency.as_str() != "USD" {
        return Err(ConnectorError::unsupported("unsupported_currency"));
    }
    if !is_valid_us_symbol(&instrument.symbol) {
        return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
    }
    let req_venue = KiwoomUsVenue::parse_exchange(&instrument.exchange)
        .ok_or_else(|| ConnectorError::unsupported("kiwoom_us_venue_required"))?;
    let venue = resolve_us_venue(transport.us_venue, Some(req_venue))?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = json!({ "stex_tp": venue.as_stex_tp(), "stk_cd": instrument.symbol });
    let (basic, _) = match transport
        .post_read_object(US_MRKCOND_PATH, "usa20100", &body, None, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let now_book = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let (book, _) = match transport
        .post_read_object(US_MRKCOND_PATH, "usa20101", &body, None, now_book, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_us_quote_pair(
        &instrument.symbol,
        venue,
        &basic,
        &book,
        observed_at,
    ))
}

fn parse_us_quote_pair(
    symbol: &str,
    venue: KiwoomUsVenue,
    basic: &Map<String, Value>,
    book: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<KiwoomQuoteSnapshot> {
    if basic
        .get("stk_cd")
        .filter(|value| !value.is_null())
        .is_some_and(|echo| echo.as_str().map(str::trim) != Some(symbol))
    {
        return Observed::Unknown {
            reason: "kiwoom_us_quote_symbol_mismatch".to_owned(),
        };
    }
    let Ok(usd) = Currency::new("USD") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let last_dec = match parse_signed_magnitude_decimal(basic.get("cur_prc"), "cur_prc") {
        Ok(d) if d > Decimal::ZERO => d,
        Ok(_) => {
            return Observed::Unknown {
                reason: "kiwoom_non_positive_price_cur_prc".to_owned(),
            };
        }
        Err(reason) => return Observed::Unknown { reason },
    };
    let price = match decimal_to_price(last_dec, &usd, "cur_prc") {
        Ok(p) => p,
        Err(reason) => return Observed::Unknown { reason },
    };
    let prev_close =
        match parse_optional_signed_price(basic.get("base_close_pric"), &usd, "base_close_pric") {
            Ok(p) => p,
            Err(reason) => return Observed::Unknown { reason },
        };
    let (bid, ask) = match parse_optional_book_pair(
        book.get("fpr_buy_bid"),
        book.get("fpr_sel_bid"),
        &usd,
        "fpr_buy_bid",
        "fpr_sel_bid",
    ) {
        Ok(pair) => pair,
        Err(reason) => return Observed::Unknown { reason },
    };
    let is_normal = basic.get("trd_susp_tp").and_then(Value::as_str) == Some("0")
        && basic.get("stk_cd").and_then(Value::as_str) == Some(symbol)
        && basic.get("stex_tp").and_then(Value::as_str) == Some(venue.as_stex_tp())
        && last_dec > Decimal::ZERO;
    let trading_status = if is_normal {
        KiwoomTradingStatus::Normal
    } else {
        KiwoomTradingStatus::SuspendedOrUnknown
    };
    Observed::Known(KiwoomQuoteSnapshot {
        quote: Quote {
            provider: Venue::Kiwoom,
            market: Market::Us,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price,
            observed_at,
        },
        bid,
        ask,
        prev_close,
        trading_status,
    })
}

pub(crate) async fn fetch_us_balances<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    fetch_us_cash(transport, clock, deadline).await
}

pub(crate) async fn fetch_us_cash<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let collected = match transport
        .collect_list_rows(
            US_ACNT_PATH,
            "ust21110",
            &json!({}),
            "result_list",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_us_cash_observation(
        &collected.items,
        collected.last_observed_at,
    ))
}

fn parse_us_cash_observation(rows: &[Value], observed_at: UtcInstant) -> Observed<BalanceSnapshot> {
    let mut usd_rows = Vec::new();
    for raw in rows {
        let Some(obj) = raw.as_object() else {
            return Observed::Unknown {
                reason: "kiwoom_us_cash_non_object_row".to_owned(),
            };
        };
        if obj.get("crnc_code").and_then(Value::as_str) == Some("USD") {
            usd_rows.push(obj);
        }
    }
    let usd_row = match usd_rows.as_slice() {
        [] => {
            return Observed::Unknown {
                reason: "kiwoom_us_cash_missing_usd_row".to_owned(),
            };
        }
        [only] => *only,
        _ => {
            return Observed::Unknown {
                reason: "kiwoom_us_cash_duplicate_usd_row".to_owned(),
            };
        }
    };
    let fc_entra = match parse_non_negative_decimal_str(usd_row.get("fc_entra"), "fc_entra") {
        Ok(v) => v,
        Err(reason) => return Observed::Unknown { reason },
    };
    let fc_pymn =
        match parse_non_negative_decimal_str(usd_row.get("fc_pymn_alowa"), "fc_pymn_alowa") {
            Ok(v) => v,
            Err(reason) => return Observed::Unknown { reason },
        };
    let free_dec = fc_entra.min(fc_pymn);
    let locked_dec = fc_entra.checked_sub(free_dec).unwrap_or(Decimal::ZERO);
    let Ok(usd) = Currency::new("USD") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let (Ok(free), Ok(locked)) = (
        decimal_to_money(free_dec, &usd, "free"),
        decimal_to_money(locked_dec, &usd, "locked"),
    ) else {
        return Observed::Unknown {
            reason: "kiwoom_us_cash_money_parse_failed".to_owned(),
        };
    };
    Observed::Known(BalanceSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Us,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: usd,
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

pub(crate) async fn fetch_us_positions<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomPositionsSnapshot>, ConnectorError> {
    let venue = resolve_us_venue(transport.us_venue, None)?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = json!({ "stex_tp": venue.as_stex_tp(), "stk_cd": "" });
    let collected = match transport
        .collect_list_rows(
            US_ACNT_PATH,
            "ust21070",
            &body,
            "result_list",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = Currency::new("USD").map_err(|_| ConnectorError::invalid_config("invalid_usd"))?;
    let mut seen = BTreeSet::new();
    let mut positions = Vec::with_capacity(collected.items.len());
    for raw in &collected.items {
        match parse_us_position_row(raw, &usd) {
            Ok(pos) if seen.insert(pos.symbol.clone()) => positions.push(pos),
            Ok(_) => {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_us_position_duplicate_symbol".to_owned(),
                });
            }
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(KiwoomPositionsSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Us,
        positions,
        pages_fetched: collected.pages_fetched,
        observed_at: collected.last_observed_at,
    }))
}

fn parse_us_position_row(raw: &Value, usd: &Currency) -> Result<KiwoomPosition, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kiwoom_us_position_non_object_row".to_owned())?;
    if obj.get("crnc_code").and_then(Value::as_str) != Some("USD") {
        return Err("kiwoom_us_position_non_usd".to_owned());
    }
    let stk_cd = required_str(obj.get("stk_cd"), "stk_cd")?;
    if !is_valid_us_symbol(stk_cd) {
        return Err("kiwoom_us_position_invalid_stk_cd".to_owned());
    }
    let name = required_str(obj.get("frgn_stk_nm"), "frgn_stk_nm")?.to_owned();
    let qty_u64 = parse_whole_u64_field(obj.get("poss_qty"), "poss_qty")?;
    let sellable_u64 = parse_whole_u64_field(obj.get("sell_alowq"), "sell_alowq")?;
    if sellable_u64 > qty_u64 {
        return Err("kiwoom_us_sellable_exceeds_quantity".to_owned());
    }
    let average_price =
        parse_non_negative_signed_price(obj.get("frgn_stk_book_uv"), usd, "frgn_stk_book_uv")?;
    let last_price = parse_non_negative_signed_price(obj.get("now_pric"), usd, "now_pric")?;
    let evlt_dec = parse_non_negative_decimal_str(obj.get("evlt_amt"), "evlt_amt")?;
    Ok(KiwoomPosition {
        symbol: stk_cd.to_owned(),
        name,
        market: Market::Us,
        quantity: u64_to_qty(qty_u64, "poss_qty")?,
        sellable: u64_to_qty(sellable_u64, "sell_alowq")?,
        average_price,
        last_price,
        market_value: decimal_to_money(evlt_dec, usd, "evlt_amt")?,
    })
}
