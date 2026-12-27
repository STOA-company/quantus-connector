//! Read-only KB Securities quote (`ivu10140` / `gss10030`) and balance (`ssqm0004` / `skqm3350`).
use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::{normalize_kb_symbol, resolve_kb_us_venue, KbUsVenue},
        http::KbTransport,
        parse::{
            currency_for_kb_market, decimal_to_money, decimal_to_price, parse_nonneg_decimal,
            parse_optional_price, parse_skqm3350_usd_cash,
        },
        read_positions::fetch_kb_positions,
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Instrument,
        Market, Product, Quote, Scope, Venue,
    },
};

/// Queries KR (`ivu10140`) or US (`gss10030`) current price quote.
pub(crate) async fn fetch_kb_quote<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    if instrument.market != scope.market {
        return Err(ConnectorError::unsupported("instrument_market_mismatch"));
    }
    if instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    let expected_ccy =
        currency_for_kb_market(scope.market).map_err(ConnectorError::invalid_config)?;
    if instrument.currency != expected_ccy {
        return Err(ConnectorError::unsupported("instrument_currency_mismatch"));
    }
    let symbol = normalize_kb_symbol(scope.market, &instrument.symbol)
        .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))?;
    match scope.market {
        Market::Kr => {
            if instrument.exchange != "KRX" {
                return Err(ConnectorError::unsupported("kb_kr_requires_krx_only"));
            }
            fetch_kr_quote(transport, scope, &symbol, expected_ccy, clock, deadline).await
        }
        Market::Us => {
            let req_venue = KbUsVenue::parse_exchange(&instrument.exchange)
                .ok_or_else(|| ConnectorError::unsupported("kb_us_venue_unsupported"))?;
            let venue = resolve_kb_us_venue(transport.us_venue, Some(req_venue))?;
            fetch_us_quote(
                transport,
                scope,
                &symbol,
                venue,
                expected_ccy,
                clock,
                deadline,
            )
            .await
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_quote<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    symbol: &str,
    krw: Currency,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    let mut body = Map::new();
    body.insert("excg_clsf".to_owned(), Value::String("1".to_owned()));
    body.insert("shrt_cd".to_owned(), Value::String(symbol.to_owned()));
    let row = match transport
        .post_read_tr(scope.mode, "ivu10140", &body, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let last = match parse_nonneg_decimal(row.get("now_prc"), "kb_quote_invalid_now_prc") {
        Ok(val) if val > Decimal::ZERO => val,
        Ok(_) => {
            return Ok(Observed::Unknown {
                reason: "kb_quote_non_positive_price".to_owned(),
            });
        }
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if let Err(reason) = verify_kr_daily_band(&row, last) {
        return Ok(Observed::Unknown { reason });
    }
    let price = match decimal_to_price(last, krw, "kb_quote_invalid_price") {
        Ok(p) => p,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(Observed::Known(Quote {
        provider: Venue::Kb,
        market: Market::Kr,
        product: Product::Spot,
        symbol: symbol.to_owned(),
        price,
        observed_at,
    }))
}

fn verify_kr_daily_band(row: &Map<String, Value>, last: Decimal) -> Result<(), String> {
    let upper = parse_optional_price(row.get("ulmt_prc"), "kb_quote_invalid_ulmt_prc")?;
    let lower = parse_optional_price(row.get("llmt_prc"), "kb_quote_invalid_llmt_prc")?;
    if let (Some(u), Some(l)) = (upper, lower) {
        if last < l || last > u {
            return Err("kb_quote_daily_band_violation".to_owned());
        }
    }
    Ok(())
}

async fn fetch_us_quote<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    symbol: &str,
    venue: KbUsVenue,
    usd: Currency,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    let mut body = Map::new();
    body.insert(
        "krx_cd".to_owned(),
        Value::String(venue.as_kb_code().to_owned()),
    );
    body.insert("is_cd".to_owned(), Value::String(symbol.to_owned()));
    let row = match transport
        .post_read_tr(scope.mode, "gss10030", &body, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if row.get("is_cd").and_then(Value::as_str) != Some(symbol)
        || row.get("krx_cd").and_then(Value::as_str) != Some(venue.as_kb_code())
    {
        return Ok(Observed::Unknown {
            reason: "kb_quote_identity_mismatch".to_owned(),
        });
    }
    let last = match parse_nonneg_decimal(row.get("now_prc_p4"), "kb_quote_invalid_now_prc_p4") {
        Ok(val) if val > Decimal::ZERO => val,
        Ok(_) => {
            return Ok(Observed::Unknown {
                reason: "kb_quote_non_positive_price".to_owned(),
            });
        }
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let price = match decimal_to_price(last, usd, "kb_quote_invalid_price") {
        Ok(p) => p,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(Observed::Known(Quote {
        provider: Venue::Kb,
        market: Market::Us,
        product: Product::Spot,
        symbol: symbol.to_owned(),
        price,
        observed_at,
    }))
}

/// Queries KR (`ssqm0004` + `ssqm2952`) or US (`skqm3350` + `spqm2226`) account balance.
///
/// Runs the corresponding positions guard so unverified KR quantities or disguised empty US
/// holdings fail closed as `Observed::Unknown` instead of reporting partial account state.
pub(crate) async fn fetch_kb_balances<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    fetch_kb_cash(transport, scope, clock, deadline).await
}

pub(crate) async fn fetch_kb_cash<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    let currency = currency_for_kb_market(scope.market).map_err(ConnectorError::invalid_config)?;
    let cash = match scope.market {
        Market::Kr => {
            let mut body = Map::new();
            body.insert("is_no".to_owned(), Value::String(String::new()));
            let data = match transport
                .post_read_tr(scope.mode, "ssqm0004", &body, deadline)
                .await
            {
                Ok(obj) => obj,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            match parse_nonneg_decimal(data.get("ordr_psbl_csh"), "kb_kr_invalid_ordr_psbl_csh") {
                Ok(val) => val,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            }
        }
        Market::Us => {
            let data = match transport
                .post_read_tr(scope.mode, "skqm3350", &Map::new(), deadline)
                .await
            {
                Ok(obj) => obj,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            match parse_skqm3350_usd_cash(&data) {
                Ok(val) => val,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            }
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    if let Observed::Unknown { reason } =
        fetch_kb_positions(transport, scope, clock, deadline).await?
    {
        return Ok(Observed::Unknown { reason });
    }
    let free = match decimal_to_money(cash, currency.clone(), "kb_balance_invalid_cash") {
        Ok(m) => m,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let locked = match decimal_to_money(Decimal::ZERO, currency.clone(), "kb_balance_zero") {
        Ok(m) => m,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(Observed::Known(BalanceSnapshot {
        provider: Venue::Kb,
        market: scope.market,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: currency,
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    }))
}
