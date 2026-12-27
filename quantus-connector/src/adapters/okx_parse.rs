//! Strict OKX V5 JSON envelope, `availBal` (`SettlementVerified`), and `acctLv` parsers.
use qb_http_client::StatusCode;
use qb_types::{time::UtcInstant, Currency, Money, Observed};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        okx::{OkxAccountConfig, OkxAccountLevel},
        okx_order_json::parse_json_reject_duplicate_keys,
    },
    core::{
        parse_strict_decimal, AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market,
        Product, Venue,
    },
};

pub(crate) fn sanitize_okx_code(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .take(32)
        .collect();
    if clean.is_empty() {
        "unknown".to_owned()
    } else {
        clean
    }
}

pub(crate) fn classify_okx_non_ok_status(status: StatusCode, body: &[u8]) -> String {
    if let Ok(payload) = serde_json::from_slice::<Value>(body) {
        if let Some(code) = payload
            .as_object()
            .and_then(|obj| obj.get("code"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty() && *c != "0")
        {
            return format!(
                "okx_http_{}_code_{}",
                status.as_u16(),
                sanitize_okx_code(code)
            );
        }
    }
    format!("okx_http_status_{}", status.as_u16())
}

pub(crate) fn unwrap_okx_envelope(body: &[u8]) -> Result<Vec<Value>, String> {
    let payload =
        parse_json_reject_duplicate_keys(body).map_err(|_| "invalid_okx_json".to_owned())?;
    let obj = payload
        .as_object()
        .ok_or_else(|| "okx_non_object_payload".to_owned())?;
    let code = obj
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| "okx_missing_code".to_owned())?;
    if code != "0" {
        return Err(format!("okx_error_{}", sanitize_okx_code(code)));
    }
    obj.get("data")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| "okx_missing_data".to_owned())
}

fn parse_avail_and_frozen(
    detail: &Map<String, Value>,
    currency: &Currency,
) -> Result<(Decimal, Money, Decimal, Money), String> {
    let avail_text = detail
        .get("availBal")
        .and_then(Value::as_str)
        .ok_or_else(|| "okx_missing_or_non_string_avail_bal".to_owned())?;
    let avail_dec = parse_strict_decimal(avail_text)
        .ok_or_else(|| "okx_invalid_decimal_avail_bal".to_owned())?;
    if avail_dec < Decimal::ZERO {
        return Err("okx_negative_avail_bal".to_owned());
    }
    let avail_money = Money::parse(avail_text, currency.clone())
        .map_err(|_| "okx_invalid_money_avail_bal".to_owned())?;
    let (frozen_dec, frozen_money) = parse_optional_frozen(detail.get("frozenBal"), currency)?;
    Ok((avail_dec, avail_money, frozen_dec, frozen_money))
}

fn parse_optional_frozen(
    raw: Option<&Value>,
    currency: &Currency,
) -> Result<(Decimal, Money), String> {
    match raw {
        None | Some(Value::Null) => Ok((
            Decimal::ZERO,
            Money::parse("0", currency.clone())
                .map_err(|_| "okx_invalid_money_frozen_bal".to_owned())?,
        )),
        Some(Value::String(text)) if text.is_empty() => Ok((
            Decimal::ZERO,
            Money::parse("0", currency.clone())
                .map_err(|_| "okx_invalid_money_frozen_bal".to_owned())?,
        )),
        Some(Value::String(text)) => {
            let dec = parse_strict_decimal(text)
                .ok_or_else(|| "okx_invalid_decimal_frozen_bal".to_owned())?;
            if dec < Decimal::ZERO {
                return Err("okx_negative_frozen_bal".to_owned());
            }
            let money = Money::parse(text, currency.clone())
                .map_err(|_| "okx_invalid_money_frozen_bal".to_owned())?;
            Ok((dec, money))
        }
        Some(_) => Err("okx_non_string_frozen_bal".to_owned()),
    }
}

fn collect_detail_objects(rows: &[Value]) -> Result<Vec<&Map<String, Value>>, String> {
    // No account row means the balance was not reported; it does not mean zero.
    if rows.is_empty() {
        return Err("okx_balance_empty_data".to_owned());
    }
    let mut out = Vec::new();
    for account in rows {
        let acct_obj = account
            .as_object()
            .ok_or_else(|| "okx_non_object_account".to_owned())?;
        let details = acct_obj
            .get("details")
            .and_then(Value::as_array)
            .ok_or_else(|| "okx_missing_details".to_owned())?;
        for detail in details {
            let detail_obj = detail
                .as_object()
                .ok_or_else(|| "okx_non_object_detail".to_owned())?;
            out.push(detail_obj);
        }
    }
    Ok(out)
}

pub(crate) fn parse_single_asset_balance(
    body: &[u8],
    asset_upper: &str,
    product: Product,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    let details = match collect_detail_objects(&rows) {
        Ok(list) => list,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Ok(target_ccy) = Currency::new(asset_upper) else {
        return Observed::Unknown {
            reason: "okx_invalid_asset_currency".to_owned(),
        };
    };
    let mut matched: Option<AssetBalance> = None;
    for detail_obj in details {
        let Some(ccy_str) = detail_obj.get("ccy").and_then(Value::as_str) else {
            return Observed::Unknown {
                reason: "okx_missing_ccy".to_owned(),
            };
        };
        if ccy_str.eq_ignore_ascii_case(asset_upper) {
            if matched.is_some() {
                return Observed::Unknown {
                    reason: "okx_duplicate_ccy_row".to_owned(),
                };
            }
            match parse_avail_and_frozen(detail_obj, &target_ccy) {
                Ok((_, free, _, locked)) => {
                    matched = Some(AssetBalance {
                        asset: target_ccy.clone(),
                        free,
                        locked,
                    });
                }
                Err(reason) => return Observed::Unknown { reason },
            }
        }
    }
    let entry = match matched {
        Some(entry) => entry,
        None => match zero_asset_balance(target_ccy) {
            Ok(entry) => entry,
            Err(reason) => return Observed::Unknown { reason },
        },
    };
    Observed::Known(BalanceSnapshot {
        provider: Venue::Okx,
        market: Market::Crypto,
        product,
        entries: vec![entry],
        available_semantics: AvailableBalanceSemantics::SettlementVerified,
        observed_at,
    })
}

fn zero_asset_balance(currency: Currency) -> Result<AssetBalance, String> {
    let free = Money::parse("0", currency.clone())
        .map_err(|_| "okx_zero_balance_init_failed".to_owned())?;
    let locked = Money::parse("0", currency.clone())
        .map_err(|_| "okx_zero_balance_init_failed".to_owned())?;
    Ok(AssetBalance {
        asset: currency,
        free,
        locked,
    })
}

pub(crate) fn parse_all_balances(
    body: &[u8],
    product: Product,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    let details = match collect_detail_objects(&rows) {
        Ok(list) => list,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut entries: Vec<AssetBalance> = Vec::new();
    let mut seen: Vec<Currency> = Vec::new();
    for detail_obj in details {
        let Some(ccy_str) = detail_obj.get("ccy").and_then(Value::as_str) else {
            return Observed::Unknown {
                reason: "okx_missing_ccy".to_owned(),
            };
        };
        let Ok(currency) = Currency::new(ccy_str.to_ascii_uppercase()) else {
            return Observed::Unknown {
                reason: "okx_invalid_ccy".to_owned(),
            };
        };
        match parse_avail_and_frozen(detail_obj, &currency) {
            Ok((avail_dec, free, frozen_dec, locked)) => {
                // Zero rows are dropped from `entries` but still count as a repeated currency.
                if seen.contains(&currency) {
                    return Observed::Unknown {
                        reason: "okx_duplicate_ccy_row".to_owned(),
                    };
                }
                seen.push(currency.clone());
                if !avail_dec.is_zero() || !frozen_dec.is_zero() {
                    entries.push(AssetBalance {
                        asset: currency,
                        free,
                        locked,
                    });
                }
            }
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(BalanceSnapshot {
        provider: Venue::Okx,
        market: Market::Crypto,
        product,
        entries,
        available_semantics: AvailableBalanceSemantics::SettlementVerified,
        observed_at,
    })
}

pub(crate) fn parse_account_config_body(
    body: &[u8],
    observed_at: UtcInstant,
) -> Observed<OkxAccountConfig> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(first) = rows.first().and_then(Value::as_object) else {
        return Observed::Unknown {
            reason: "okx_config_empty_data".to_owned(),
        };
    };
    let Some(raw_level) = first.get("acctLv") else {
        return Observed::Unknown {
            reason: "okx_config_missing_acct_lv".to_owned(),
        };
    };
    let Some(level_str) = raw_level.as_str() else {
        return Observed::Unknown {
            reason: "okx_config_non_string_acct_lv".to_owned(),
        };
    };
    if level_str.is_empty() {
        return Observed::Unknown {
            reason: "okx_config_empty_acct_lv".to_owned(),
        };
    }
    let account_level = match level_str {
        "1" => OkxAccountLevel::Simple,
        "2" => OkxAccountLevel::SingleCurrencyMargin,
        "3" => OkxAccountLevel::MultiCurrencyMargin,
        "4" => OkxAccountLevel::PortfolioMargin,
        other => {
            return Observed::Unknown {
                reason: format!("okx_config_unknown_acct_lv_{}", sanitize_okx_code(other)),
            };
        }
    };
    let pos_mode = first
        .get("posMode")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let perm = first.get("perm").and_then(Value::as_str).map(str::to_owned);
    Observed::Known(OkxAccountConfig {
        account_level,
        spot_td_mode: account_level.spot_td_mode(),
        pos_mode,
        perm,
        observed_at,
    })
}
