//! KIS US mock cash and paginated holdings (`GET inquire-present-balance`, `VTRP6504R`).
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Money, Observed, Price, Qty,
};
use serde_json::Value;

use crate::{
    adapters::kis::wire::{
        parse_kis_envelope, parse_kis_tr_cont, parse_non_negative_decimal, parse_whole_u64,
        validate_mock_scope, KisTransport,
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Market, Product,
        Scope, Venue,
    },
};

const PRESENT_BALANCE_PATH: &str = "/uapi/overseas-stock/v1/trading/inquire-present-balance";
const PRESENT_BALANCE_MOCK_TR_ID: &str = "VTRP6504R";

/// Exact USD cash snapshot from KIS US mock `VTRP6504R` `output2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsCashSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub cash_available: Money,
    pub deposit: Money,
    pub withdrawable: Money,
    pub observed_at: UtcInstant,
}

/// Verified US equity holding row parsed from KIS `VTRP6504R` `output1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsHolding {
    pub symbol: String,
    pub name: String,
    pub exchange_code: String,
    pub product_type_code: String,
    pub buy_currency: String,
    pub loan_date: String,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete, deduplicated US mock holdings snapshot across all `VTRP6504R` pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsHoldingsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<KisUsHolding>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

type UsHoldingKey = (String, String, String, String, String);

pub(crate) async fn fetch_us_mock_cash<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisUsCashSnapshot>, ConnectorError> {
    validate_mock_scope(scope, Market::Us)?;
    if transport.is_integrated {
        return Err(ConnectorError::unsupported(
            "kis_mock_integrated_margin_unsupported",
        ));
    }
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let target = build_present_balance_target(transport);
    let resp = match transport
        .send_get(&target, PRESENT_BALANCE_MOCK_TR_ID, None, deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let envelope = match parse_kis_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_us_cash_output2(&envelope, observed_at))
}

pub(crate) async fn fetch_us_mock_balance_snapshot<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    match fetch_us_mock_cash(transport, scope, clock, deadline).await? {
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
        Observed::Known(cash) => {
            let usd = cash.cash_available.currency().clone();
            let locked = cash
                .deposit
                .checked_sub(&cash.cash_available)
                .map_err(|_| ConnectorError::invalid_config("kis_us_cash_sub_failed"))?;
            Ok(Observed::Known(BalanceSnapshot {
                provider: Venue::Kis,
                market: Market::Us,
                product: Product::Spot,
                entries: vec![AssetBalance {
                    asset: usd,
                    free: cash.cash_available,
                    locked,
                }],
                available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
                observed_at: cash.observed_at,
            }))
        }
    }
}

pub(crate) async fn fetch_us_mock_holdings<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisUsHoldingsSnapshot>, ConnectorError> {
    validate_mock_scope(scope, Market::Us)?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let usd = Currency::new("USD").map_err(|_| ConnectorError::invalid_config("invalid_usd"))?;
    let target = build_present_balance_target(transport);

    let mut seen: BTreeMap<UsHoldingKey, serde_json::Map<String, Value>> = BTreeMap::new();
    let mut positions = Vec::new();

    for page_index in 0..transport.max_pages {
        let tr_cont_req = if page_index == 0 { None } else { Some("N") };
        let resp = match transport
            .send_get(&target, PRESENT_BALANCE_MOCK_TR_ID, tr_cont_req, deadline)
            .await
        {
            Ok(resp) => resp,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        let has_more = match parse_kis_tr_cont(&resp.headers) {
            Ok(more) => more,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        let envelope = match parse_kis_envelope(&resp) {
            Ok(map) => map,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        let Some(rows_val) = envelope.get("output1").and_then(Value::as_array) else {
            return Ok(Observed::Unknown {
                reason: "kis_us_holdings_missing_output1".to_owned(),
            });
        };
        if let Err(reason) = merge_holdings_page(rows_val, &usd, &mut seen, &mut positions) {
            return Ok(Observed::Unknown { reason });
        }
        if !has_more {
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            return Ok(Observed::Known(KisUsHoldingsSnapshot {
                provider: Venue::Kis,
                market: Market::Us,
                positions,
                pages_fetched: page_index + 1,
                observed_at,
            }));
        }
    }

    Ok(Observed::Unknown {
        reason: "kis_us_holdings_page_limit_exceeded".to_owned(),
    })
}

fn build_present_balance_target(transport: &KisTransport) -> String {
    format!(
        "{PRESENT_BALANCE_PATH}?CANO={}&ACNT_PRDT_CD={}&WCRC_FRCR_DVSN_CD=02&NATN_CD=840&TR_MKET_CD=00&INQR_DVSN_CD=01",
        transport.account.cano, transport.account.acnt_prdt_cd,
    )
}

fn parse_us_cash_output2(
    envelope: &serde_json::Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<KisUsCashSnapshot> {
    let Some(rows) = envelope.get("output2").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "kis_us_cash_missing_output2".to_owned(),
        };
    };
    let mut usd_rows = Vec::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Observed::Unknown {
                reason: "kis_us_cash_non_object_row".to_owned(),
            };
        };
        if obj.get("crcy_cd").and_then(Value::as_str).map(str::trim) == Some("USD") {
            usd_rows.push(obj);
        }
    }
    let Some(usd_row) = (match usd_rows.as_slice() {
        [] => {
            return Observed::Unknown {
                reason: "kis_us_cash_missing_usd_row".to_owned(),
            };
        }
        [only] => Some(*only),
        _ => {
            return Observed::Unknown {
                reason: "kis_us_cash_duplicate_usd_row".to_owned(),
            };
        }
    }) else {
        return Observed::Unknown {
            reason: "kis_us_cash_missing_usd_row".to_owned(),
        };
    };
    let deposit_dec =
        match parse_non_negative_decimal(usd_row.get("frcr_dncl_amt_2"), "frcr_dncl_amt_2") {
            Ok(dec) => dec,
            Err(reason) => return Observed::Unknown { reason },
        };
    let withdrawable_dec = match parse_non_negative_decimal(
        usd_row.get("frcr_drwg_psbl_amt_1"),
        "frcr_drwg_psbl_amt_1",
    ) {
        Ok(dec) => dec,
        Err(reason) => return Observed::Unknown { reason },
    };
    let min_dec = deposit_dec.min(withdrawable_dec);
    let Ok(usd) = Currency::new("USD") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let (Ok(cash_available), Ok(deposit), Ok(withdrawable)) = (
        Money::parse(&min_dec.normalize().to_string(), usd.clone()),
        Money::parse(&deposit_dec.normalize().to_string(), usd.clone()),
        Money::parse(&withdrawable_dec.normalize().to_string(), usd),
    ) else {
        return Observed::Unknown {
            reason: "kis_us_cash_money_parse_failed".to_owned(),
        };
    };
    Observed::Known(KisUsCashSnapshot {
        provider: Venue::Kis,
        market: Market::Us,
        cash_available,
        deposit,
        withdrawable,
        observed_at,
    })
}

fn merge_holdings_page(
    rows: &[Value],
    usd: &Currency,
    seen: &mut BTreeMap<UsHoldingKey, serde_json::Map<String, Value>>,
    positions: &mut Vec<KisUsHolding>,
) -> Result<(), String> {
    for raw in rows {
        let (key, raw_obj, holding) = parse_holding_row(raw, usd)?;
        if let Some(existing) = seen.get(&key) {
            if existing != &raw_obj {
                return Err("kis_us_holdings_duplicate_conflict".to_owned());
            }
            continue;
        }
        seen.insert(key, raw_obj);
        positions.push(holding);
    }
    Ok(())
}

fn parse_holding_row(
    raw: &Value,
    usd: &Currency,
) -> Result<(UsHoldingKey, serde_json::Map<String, Value>, KisUsHolding), String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kis_us_holdings_non_object_row".to_owned())?;
    let symbol = obj
        .get("pdno")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "kis_us_holdings_missing_pdno".to_owned())?;
    let name = opt_str(obj.get("prdt_name"), "prdt_name")?;
    let exchange_code = opt_str(obj.get("ovrs_excg_cd"), "ovrs_excg_cd")?;
    let product_type_code = opt_str(obj.get("prdt_type_cd"), "prdt_type_cd")?;
    let buy_currency = opt_str(obj.get("buy_crcy_cd"), "buy_crcy_cd")?;
    let loan_date = opt_str(obj.get("loan_dt"), "loan_dt")?;

    let held_u64 = parse_whole_u64(obj.get("ccld_qty_smtl1"), "ccld_qty_smtl1")?;
    let sellable_u64 = parse_whole_u64(obj.get("ord_psbl_qty1"), "ord_psbl_qty1")?;
    if sellable_u64 > held_u64 {
        return Err("kis_us_sellable_exceeds_held".to_owned());
    }
    let avg_dec = parse_non_negative_decimal(obj.get("avg_unpr3"), "avg_unpr3")?;
    let last_dec = parse_non_negative_decimal(obj.get("ovrs_now_pric1"), "ovrs_now_pric1")?;
    let val_dec = parse_non_negative_decimal(obj.get("frcr_evlu_amt2"), "frcr_evlu_amt2")?;

    let row_ccy = if buy_currency.is_empty() {
        usd.clone()
    } else {
        Currency::new(buy_currency.as_str())
            .map_err(|_| "kis_us_holdings_invalid_buy_crcy_cd".to_owned())?
    };
    let key = (
        symbol.to_owned(),
        exchange_code.clone(),
        product_type_code.clone(),
        buy_currency.clone(),
        loan_date.clone(),
    );
    let holding = KisUsHolding {
        symbol: symbol.to_owned(),
        name,
        exchange_code,
        product_type_code,
        buy_currency,
        loan_date,
        quantity: Qty::parse(&held_u64.to_string())
            .map_err(|_| "kis_us_holdings_invalid_qty".to_owned())?,
        sellable: Qty::parse(&sellable_u64.to_string())
            .map_err(|_| "kis_us_holdings_invalid_sellable".to_owned())?,
        average_price: Price::parse(&avg_dec.normalize().to_string(), row_ccy.clone())
            .map_err(|_| "kis_us_holdings_invalid_avg_unpr3".to_owned())?,
        last_price: Price::parse(&last_dec.normalize().to_string(), row_ccy.clone())
            .map_err(|_| "kis_us_holdings_invalid_ovrs_now_pric1".to_owned())?,
        market_value: Money::parse(&val_dec.normalize().to_string(), row_ccy)
            .map_err(|_| "kis_us_holdings_invalid_frcr_evlu_amt2".to_owned())?,
    };
    Ok((key, obj.clone(), holding))
}

fn opt_str(raw: Option<&Value>, field: &str) -> Result<String, String> {
    match raw {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("kis_us_holdings_non_string_{field}"))
        }
    }
}
