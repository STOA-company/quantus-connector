//! Read-only KB orderable cash (`ssqm1802` / `skqm2106`) and ISIN (`siqm4900`) resolution.
use std::collections::BTreeMap;

use qb_types::{time::Deadline, Money, Observed};
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::normalize_kb_symbol,
        errors::KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
        http::KbTransport,
        parse::{currency_for_kb_market, decimal_to_money, parse_nonneg_decimal},
    },
    core::{ConnectorError, Market, Mode, Scope},
};

/// Queries symbol-specific orderable cash (`ssqm1802` for KR; `skqm2106` for US requiring `is_integrated`).
pub(crate) async fn fetch_kb_orderable_cash(
    transport: &KbTransport,
    scope: &Scope,
    symbol: &str,
    deadline: Deadline,
) -> Result<Observed<Money>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    let code = normalize_kb_symbol(scope.market, symbol)
        .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))?;
    let currency = currency_for_kb_market(scope.market).map_err(ConnectorError::invalid_config)?;
    let (tr, field_in, field_out) = match scope.market {
        Market::Kr => ("ssqm1802", "is_no", "pcnt100_ordr_psbl_amt"),
        Market::Us => {
            if !transport.is_integrated {
                return Err(ConnectorError::unsupported(
                    KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
                ));
            }
            ("skqm2106", "stnd_is_cd", "fcrncy_unty_ordr_psbl_amt_p2")
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let mut body = Map::new();
    body.insert(field_in.to_owned(), Value::String(code));
    let data = match transport
        .post_read_tr(scope.mode, tr, &body, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let amount = match parse_nonneg_decimal(data.get(field_out), "kb_orderable_invalid_amount") {
        Ok(val) => val,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    match decimal_to_money(amount, currency, "kb_orderable_invalid_money") {
        Ok(money) => Ok(Observed::Known(money)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

/// Resolves a broker response symbol, binding 12-char KR standard ISIN codes exclusively through
/// `symbol_map` or official `SIQM4900` (never slicing an ISIN into a short ticker).
pub(crate) async fn resolve_kb_response_symbol(
    transport: &KbTransport,
    mode: Mode,
    raw_opt: Option<&str>,
    market: Market,
    cache: &mut BTreeMap<String, String>,
    deadline: Deadline,
) -> Result<String, String> {
    let raw = raw_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "kb_response_symbol_missing".to_owned())?;
    let candidate = cache.get(raw).map(String::as_str).unwrap_or(raw);
    if let Some(norm) = normalize_kb_symbol(market, candidate) {
        return Ok(norm);
    }
    if market != Market::Kr || raw.len() != 12 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("kb_response_symbol_unverified".to_owned());
    }
    let mut body = Map::new();
    body.insert("stnd_is_cd".to_owned(), Value::String(raw.to_owned()));
    let mapped_row = transport
        .post_read_tr(mode, "siqm4900", &body, deadline)
        .await?;
    let returned_std = mapped_row
        .get("stnd_is_cd")
        .and_then(Value::as_str)
        .map(str::trim);
    if returned_std != Some(raw) {
        return Err("kb_siqm4900_identity_mismatch".to_owned());
    }
    let short_raw = mapped_row
        .get("shrt_is_cd")
        .and_then(Value::as_str)
        .ok_or_else(|| "kb_siqm4900_invalid_short_code".to_owned())?;
    let norm = normalize_kb_symbol(Market::Kr, short_raw)
        .ok_or_else(|| "kb_siqm4900_invalid_short_code".to_owned())?;
    cache.insert(raw.to_owned(), norm.clone());
    Ok(norm)
}
