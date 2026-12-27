//! DBFI KR/US balance, buying-power (`able-orderqty`), and equity position parsers.
use qb_types::{time::UtcInstant, Currency, Observed};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::{
        read_parse::{
            currency_for_market, decimal_to_money, decimal_to_price, first_non_empty,
            is_valid_us_symbol, normalize_kr_symbol, parse_non_negative_decimal,
            parse_optional_qty, parse_whole_u64, resolve_kr_available_cash, u64_to_qty,
            validate_kr_deposit_out1, KR_OUT1_TOTAL_KEYS,
        },
        types::{DbfiOrderableSnapshot, DbfiPosition},
    },
    core::{AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market, Product, Venue},
    order::OrderSide,
};

pub(crate) fn parse_kr_balance_pair(
    balance_pages: &[Map<String, Value>],
    deposit_obj: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_kr_balance_inner(balance_pages, deposit_obj, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_balance_inner(
    balance_pages: &[Map<String, Value>],
    deposit_obj: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let last_bal = balance_pages
        .last()
        .and_then(|p| p.get("Out"))
        .and_then(Value::as_object)
        .ok_or_else(|| "dbfi_kr_balance_missing_out".to_owned())?;
    let dep_out = deposit_obj
        .get("Out")
        .and_then(Value::as_object)
        .ok_or_else(|| "dbfi_kr_deposit_missing_out".to_owned())?;
    let dep_out1 = validate_kr_deposit_out1(deposit_obj)?;
    let raw_free_dec = resolve_kr_available_cash(dep_out, last_bal, dep_out1)?;
    let total_dec = match first_non_empty(dep_out, &["Dps2", "Dps", "DpsastAmt", "EvalDpstgTotamt"])
        .or_else(|| first_non_empty(last_bal, &["Dps2", "DpsastAmt", "EvalDpstgTotamt"]))
        .or_else(|| dep_out1.and_then(|o1| first_non_empty(o1, KR_OUT1_TOTAL_KEYS)))
    {
        Some(v) => parse_non_negative_decimal(Some(v), "deposit_total")?,
        None => raw_free_dec,
    };
    // Conservative lower bound: clamp free cash to `total_dec` so contradictory responses cannot
    // report `free > total` and `locked = total - free` stays non-negative via `checked_sub`.
    let free_dec = raw_free_dec.min(total_dec);
    let locked_dec = total_dec
        .checked_sub(free_dec)
        .ok_or_else(|| "dbfi_kr_locked_underflow".to_owned())?;
    let krw = currency_for_market(Market::Kr)?;
    Ok(BalanceSnapshot {
        provider: Venue::Dbfi,
        market: Market::Kr,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: krw.clone(),
            free: decimal_to_money(free_dec, &krw, "free")?,
            locked: decimal_to_money(locked_dec, &krw, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

pub(crate) fn parse_us_balance_pages(
    pages: &[Map<String, Value>],
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_us_balance_inner(pages, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_us_balance_inner(
    pages: &[Map<String, Value>],
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let mut has_currency_rows = false;
    let mut usd_rows = Vec::new();
    for page in pages {
        if let Some(arr) = page.get("Out1").and_then(Value::as_array) {
            for item in arr {
                let row = item
                    .as_object()
                    .ok_or_else(|| "dbfi_us_balance_non_object_row".to_owned())?;
                if let Some(ccy_val) = row.get("CrcyCode").and_then(Value::as_str) {
                    has_currency_rows = true;
                    if ccy_val == "USD" {
                        usd_rows.push(row);
                    }
                }
            }
        }
    }
    let (free_dec, locked_dec) = if has_currency_rows {
        let [usd_row] = usd_rows.as_slice() else {
            return Err("dbfi_us_balance_requires_single_usd_row".to_owned());
        };
        let fcurr_dps = parse_non_negative_decimal(usd_row.get("FcurrDps"), "FcurrDps")?;
        let mnyout_able =
            parse_non_negative_decimal(usd_row.get("AstkMnyoutAbleAmt"), "AstkMnyoutAbleAmt")?;
        let free = fcurr_dps.min(mnyout_able);
        let locked = fcurr_dps.checked_sub(free).unwrap_or(Decimal::ZERO);
        (free, locked)
    } else {
        let out = pages
            .last()
            .and_then(|p| p.get("Out"))
            .and_then(Value::as_object)
            .ok_or_else(|| "dbfi_us_balance_missing_out".to_owned())?;
        let free = parse_non_negative_decimal(out.get("OrdAbleAmt"), "OrdAbleAmt")?;
        let total = match first_non_empty(out, &["DpsastTotAmt", "DpsastAmt"]) {
            Some(v) => parse_non_negative_decimal(Some(v), "DpsastTotAmt")?,
            None => free,
        };
        let locked = if total >= free {
            total.checked_sub(free).unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        (free, locked)
    };
    let usd = currency_for_market(Market::Us)?;
    Ok(BalanceSnapshot {
        provider: Venue::Dbfi,
        market: Market::Us,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: usd.clone(),
            free: decimal_to_money(free_dec, &usd, "free")?,
            locked: decimal_to_money(locked_dec, &usd, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

pub(crate) fn parse_orderable_response(
    obj: &Map<String, Value>,
    market: Market,
    symbol: &str,
    side: OrderSide,
    is_integrated: bool,
    observed_at: UtcInstant,
) -> Observed<DbfiOrderableSnapshot> {
    match parse_orderable_inner(obj, market, symbol, side, is_integrated, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_orderable_inner(
    obj: &Map<String, Value>,
    market: Market,
    symbol: &str,
    side: OrderSide,
    is_integrated: bool,
    observed_at: UtcInstant,
) -> Result<DbfiOrderableSnapshot, String> {
    let out = obj
        .get("Out")
        .and_then(Value::as_object)
        .ok_or_else(|| "dbfi_orderable_missing_out".to_owned())?;
    let ccy = currency_for_market(market)?;
    let (cash_dec, qty_opt) = match market {
        Market::Kr => {
            let cash_val = first_non_empty(out, &["MgnRat100pctOrdAbleAmt", "OrdAbleAmt"])
                .ok_or_else(|| "dbfi_kr_missing_orderable_cash".to_owned())?;
            let cash = parse_non_negative_decimal(Some(cash_val), "MgnRat100pctOrdAbleAmt")?;
            let qty = parse_optional_qty(
                first_non_empty(out, &["MgnRat100pctOrdAbleQty", "OrdAbleQty"]),
                "OrdAbleQty",
            )?;
            (cash, qty)
        }
        Market::Us => {
            if is_integrated && out.get("CsldtMgnUseYn").and_then(Value::as_str) != Some("Y") {
                return Err("dbfi_us_integrated_margin_unconfirmed".to_owned());
            }
            let key = if is_integrated {
                "AstkOrdAbleAmt0"
            } else {
                "AstkOrdAbleAmt"
            };
            let cash = parse_non_negative_decimal(out.get(key), key)?;
            let qty = parse_optional_qty(out.get("AstkOrdAbleQty"), "AstkOrdAbleQty")?;
            (cash, qty)
        }
        Market::Crypto => return Err("unsupported_market".to_owned()),
    };
    Ok(DbfiOrderableSnapshot {
        provider: Venue::Dbfi,
        market,
        symbol: symbol.to_owned(),
        side,
        orderable_cash: decimal_to_money(cash_dec, &ccy, "orderable_cash")?,
        orderable_qty: qty_opt,
        is_integrated_margin: is_integrated,
        observed_at,
    })
}

pub(crate) fn parse_kr_position_row(
    raw: &Value,
    krw: &Currency,
) -> Result<Option<DbfiPosition>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "dbfi_kr_position_non_object".to_owned())?;
    let qty_u64 = parse_whole_u64(first_non_empty(obj, &["BalQty0", "BalQty"]), "BalQty0")?;
    if qty_u64 == 0 {
        return Ok(None);
    }
    let isu_no = obj
        .get("IsuNo")
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_kr_position_missing_isu_no".to_owned())?;
    let symbol =
        normalize_kr_symbol(isu_no).ok_or_else(|| "dbfi_kr_position_invalid_isu_no".to_owned())?;
    let name = obj
        .get("IsuNm")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let sellable = match first_non_empty(obj, &["AbleQty"]) {
        Some(v) => {
            let s = parse_whole_u64(Some(v), "AbleQty")?;
            if s > qty_u64 {
                return Err("dbfi_kr_sellable_exceeds_quantity".to_owned());
            }
            Some(u64_to_qty(s, "AbleQty")?)
        }
        None => None,
    };
    let pchs_amt = parse_non_negative_decimal(obj.get("PchsAmt"), "PchsAmt")?;
    let avg_dec = pchs_amt
        .checked_div(Decimal::from(qty_u64))
        .ok_or_else(|| "dbfi_kr_avg_price_div_error".to_owned())?;
    let last_dec = parse_non_negative_decimal(obj.get("NowPrc"), "NowPrc")?;
    let eval_dec = parse_non_negative_decimal(obj.get("EvalAmt"), "EvalAmt")?;
    Ok(Some(DbfiPosition {
        symbol,
        name,
        market: Market::Kr,
        quantity: u64_to_qty(qty_u64, "BalQty0")?,
        sellable,
        average_price: decimal_to_price(avg_dec, krw, "PchsAmt")?,
        last_price: decimal_to_price(last_dec, krw, "NowPrc")?,
        market_value: decimal_to_money(eval_dec, krw, "EvalAmt")?,
    }))
}

pub(crate) fn parse_us_position_row(
    raw: &Value,
    usd: &Currency,
) -> Result<Option<DbfiPosition>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "dbfi_us_position_non_object".to_owned())?;
    if let Some(ccy) = obj.get("CrcyCode").and_then(Value::as_str) {
        if ccy != "USD" {
            return Err("dbfi_us_position_non_usd".to_owned());
        }
    }
    let qty_u64 = parse_whole_u64(
        first_non_empty(obj, &["AstkExecBaseQty", "BalQty"]),
        "AstkExecBaseQty",
    )?;
    if qty_u64 == 0 {
        return Ok(None);
    }
    let raw_sym = first_non_empty(obj, &["SymCode", "AstkIsuNo"])
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_us_position_missing_symbol".to_owned())?;
    if !is_valid_us_symbol(raw_sym) {
        return Err("dbfi_us_position_invalid_symbol".to_owned());
    }
    let name = first_non_empty(obj, &["AstkHanglIsuNm", "IsuNm"])
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let sellable = match first_non_empty(obj, &["AstkOrdAbleQty"]) {
        Some(v) => {
            let s = parse_whole_u64(Some(v), "AstkOrdAbleQty")?;
            if s > qty_u64 {
                return Err("dbfi_us_sellable_exceeds_quantity".to_owned());
            }
            Some(u64_to_qty(s, "AstkOrdAbleQty")?)
        }
        None => None,
    };
    let avg_dec = match first_non_empty(obj, &["AstkAvrPchsPrc"]) {
        Some(v) => parse_non_negative_decimal(Some(v), "AstkAvrPchsPrc")?,
        None => {
            let pchs = parse_non_negative_decimal(obj.get("PchsAmt"), "PchsAmt")?;
            pchs.checked_div(Decimal::from(qty_u64))
                .ok_or_else(|| "dbfi_us_avg_price_div_error".to_owned())?
        }
    };
    let last_dec = parse_non_negative_decimal(
        first_non_empty(obj, &["AstkNowPrc", "NowPrc"]),
        "AstkNowPrc",
    )?;
    let eval_dec = parse_non_negative_decimal(
        first_non_empty(obj, &["AstkEvalAmt", "EvalAmt"]),
        "AstkEvalAmt",
    )?;
    Ok(Some(DbfiPosition {
        symbol: raw_sym.to_owned(),
        name,
        market: Market::Us,
        quantity: u64_to_qty(qty_u64, "AstkExecBaseQty")?,
        sellable,
        average_price: decimal_to_price(avg_dec, usd, "AstkAvrPchsPrc")?,
        last_price: decimal_to_price(last_dec, usd, "AstkNowPrc")?,
        market_value: decimal_to_money(eval_dec, usd, "AstkEvalAmt")?,
    }))
}
