//! KIS domestic KR mock/paper holdings (`GET inquire-balance`, `VTTC8434R`, `output1`). .
//!
//! Same request as the KR cash read (`kr_balance`). One page only: when KIS says more pages
//! follow (`tr_cont` F/M) the read is `Unknown`, never a silently partial holdings list.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Money, Observed, Price, Qty,
};
use serde_json::{Map, Value};

use crate::{
    adapters::kis::{
        env::require_allowed_kis_read_origin,
        kr_balance::{build_kr_balance_target, parse_kr_balance_envelope, KR_BALANCE_MOCK_TR_ID},
        wire::{
            parse_kis_tr_cont, parse_non_negative_decimal, parse_whole_u64, validate_mock_scope,
            KisTransport,
        },
    },
    core::{ConnectorError, Market, Scope, Venue},
};

/// One verified domestic holding row from `output1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisKrHolding {
    pub symbol: String,
    pub name: String,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete single-page KR holdings snapshot (rows with zero quantity are dropped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisKrHoldingsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<KisKrHolding>,
    pub observed_at: UtcInstant,
}

pub(crate) async fn fetch_kr_mock_holdings<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisKrHoldingsSnapshot>, ConnectorError> {
    validate_mock_scope(scope, Market::Kr)?;
    require_allowed_kis_read_origin(
        transport.origin(),
        transport.allow_approved_external_read_hosts(),
    )?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let target = build_kr_balance_target(transport);
    let resp = match transport
        .send_get(&target, KR_BALANCE_MOCK_TR_ID, None, deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    match parse_kis_tr_cont(&resp.headers) {
        Ok(false) => {}
        Ok(true) => {
            return Ok(Observed::Unknown {
                reason: "kis_kr_holdings_more_pages".to_owned(),
            })
        }
        Err(reason) => return Ok(Observed::Unknown { reason }),
    }
    let envelope = match parse_kr_balance_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(match parse_output1(&envelope) {
        Ok(positions) => Observed::Known(KisKrHoldingsSnapshot {
            provider: Venue::Kis,
            market: Market::Kr,
            positions,
            observed_at,
        }),
        Err(reason) => Observed::Unknown { reason },
    })
}

fn parse_output1(envelope: &Map<String, Value>) -> Result<Vec<KisKrHolding>, String> {
    let rows = envelope
        .get("output1")
        .and_then(Value::as_array)
        .ok_or_else(|| "kis_kr_holdings_missing_output1".to_owned())?;
    let krw = Currency::new("KRW").map_err(|_| "invalid_currency".to_owned())?;
    let mut out: Vec<KisKrHolding> = Vec::new();
    for raw in rows {
        let Some(holding) = parse_row(raw, &krw)? else {
            continue;
        };
        if out.iter().any(|seen| seen.symbol == holding.symbol) {
            return Err("kis_kr_holdings_duplicate_symbol".to_owned());
        }
        out.push(holding);
    }
    Ok(out)
}

fn parse_row(raw: &Value, krw: &Currency) -> Result<Option<KisKrHolding>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kis_kr_holdings_non_object_row".to_owned())?;
    let symbol = obj
        .get("pdno")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| "kis_kr_holdings_missing_pdno".to_owned())?;
    let held = parse_whole_u64(obj.get("hldg_qty"), "hldg_qty")?;
    if held == 0 {
        return Ok(None);
    }
    let sellable = parse_whole_u64(obj.get("ord_psbl_qty"), "ord_psbl_qty")?;
    if sellable > held {
        return Err("kis_kr_sellable_exceeds_held".to_owned());
    }
    let avg = parse_non_negative_decimal(obj.get("pchs_avg_pric"), "pchs_avg_pric")?;
    let last = parse_non_negative_decimal(obj.get("prpr"), "prpr")?;
    let value = parse_non_negative_decimal(obj.get("evlu_amt"), "evlu_amt")?;
    let name = match obj.get("prdt_name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(_) => return Err("kis_kr_holdings_non_string_prdt_name".to_owned()),
    };
    let invalid = |field: &str| format!("kis_kr_holdings_invalid_{field}");
    Ok(Some(KisKrHolding {
        symbol: symbol.to_owned(),
        name,
        quantity: Qty::parse(&held.to_string()).map_err(|_| invalid("hldg_qty"))?,
        sellable: Qty::parse(&sellable.to_string()).map_err(|_| invalid("ord_psbl_qty"))?,
        average_price: Price::parse(&avg.normalize().to_string(), krw.clone())
            .map_err(|_| invalid("pchs_avg_pric"))?,
        last_price: Price::parse(&last.normalize().to_string(), krw.clone())
            .map_err(|_| invalid("prpr"))?,
        market_value: Money::parse(&value.normalize().to_string(), krw.clone())
            .map_err(|_| invalid("evlu_amt"))?,
    }))
}
