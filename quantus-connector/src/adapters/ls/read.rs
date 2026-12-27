//! LS Securities read-only KR & US quote, rules, balances, and account-binding verification.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::json;

use crate::{
    adapters::ls::{
        env::{resolve_us_venue, validate_ls_read_scope, verify_ls_account_binding, LsUsVenue},
        http::LsTransport,
        parse::{
            is_valid_us_symbol, normalize_account_no, normalize_kr_input_symbol, required_str,
        },
        read_parse::{
            parse_kr_balance_object, parse_kr_t1101_quote, parse_kr_t1102_rules,
            parse_us_balance_object, parse_us_quote_pair,
        },
        types::{LsAccountVerification, LsQuoteSnapshot, LsRulesSnapshot},
    },
    core::{
        AssetClass, BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope,
        Venue,
    },
};

pub(crate) const KR_MARKET_DATA_PATH: &str = "/stock/market-data";
pub(crate) const KR_ACCNO_PATH: &str = "/stock/accno";
pub(crate) const US_MARKET_DATA_PATH: &str = "/overseas-stock/market-data";
pub(crate) const US_ACCNO_PATH: &str = "/overseas-stock/accno";

pub(crate) async fn fetch_quote<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    match fetch_quote_snapshot(transport, scope, instrument, clock, deadline).await? {
        Observed::Known(snap) => Ok(Observed::Known(snap.quote)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_quote_snapshot<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsQuoteSnapshot>, ConnectorError> {
    let target = validate_quote_instrument(transport, scope, instrument)?;
    match target {
        QuoteTarget::Kr(code) => {
            let body = json!({ "t1101InBlock": { "shcode": code } });
            let obj = match transport
                .post_single_page_read(KR_MARKET_DATA_PATH, "t1101", &body, false, deadline)
                .await
            {
                Ok(map) => map,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            Ok(parse_kr_t1101_quote(&obj, &code, observed_at))
        }
        QuoteTarget::Us { symbol, venue } => {
            fetch_us_quote_pair(transport, &symbol, venue, clock, deadline).await
        }
    }
}

pub(crate) async fn fetch_rules<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsRulesSnapshot>, ConnectorError> {
    let target = validate_quote_instrument(transport, scope, instrument)?;
    match target {
        QuoteTarget::Kr(code) => {
            let body = json!({ "t1102InBlock": { "shcode": code, "exchgubun": "K" } });
            let obj = match transport
                .post_single_page_read(KR_MARKET_DATA_PATH, "t1102", &body, false, deadline)
                .await
            {
                Ok(map) => map,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            Ok(parse_kr_t1102_rules(&obj, &code, observed_at))
        }
        QuoteTarget::Us { symbol, venue } => {
            match fetch_us_quote_pair(transport, &symbol, venue, clock, deadline).await? {
                Observed::Known(snap) => Ok(Observed::Known(LsRulesSnapshot {
                    provider: Venue::Ls,
                    market: Market::Us,
                    symbol: snap.quote.symbol,
                    last_price: snap.quote.price,
                    limit_up: None,
                    limit_down: None,
                    halted: snap.halted,
                    observed_at: snap.quote.observed_at,
                })),
                Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
            }
        }
    }
}

pub(crate) async fn fetch_balances<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    fetch_cash(transport, scope, clock, deadline).await
}

pub(crate) async fn fetch_cash<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = verify_ls_account_binding(scope, transport.account_ref()) {
        return Ok(Observed::Unknown { reason });
    }
    match scope.market {
        Market::Kr => {
            let body = json!({ "CSPAQ12200InBlock1": { "BalCreTp": "0" } });
            let obj = match transport
                .post_single_page_read(KR_ACCNO_PATH, "CSPAQ12200", &body, false, deadline)
                .await
            {
                Ok(map) => map,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            let balance =
                parse_kr_balance_object(&obj, transport.bound_account.as_deref(), observed_at);
            Ok(balance)
        }
        Market::Us => {
            let body = json!({
                "COSOQ00201InBlock1": {
                    "RecCnt": 1,
                    "BaseDt": "",
                    "CrcyCode": "USD",
                    "AstkBalTpCode": "10",
                }
            });
            let obj = match transport
                .post_single_page_read(US_ACCNO_PATH, "COSOQ00201", &body, true, deadline)
                .await
            {
                Ok(map) => map,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            let balance = parse_us_balance_object(&obj, observed_at);
            Ok(balance)
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

/// Verifies broker token-to-account binding via KR `CSPAQ12200` or US `COSOQ02701`.
pub(crate) async fn fetch_verify_account<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsAccountVerification>, ConnectorError> {
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    let Some(bound) = transport.bound_account.as_deref() else {
        return Ok(Observed::Unknown {
            reason: "ls_bound_account_missing".to_owned(),
        });
    };
    if transport.account_ref() != Some(scope.account_ref.as_str()) {
        return Ok(Observed::Unknown {
            reason: "ls_bound_account_mismatch".to_owned(),
        });
    }
    let (path, tr_cd, block_key, body) = match scope.market {
        Market::Kr => (
            KR_ACCNO_PATH,
            "CSPAQ12200",
            "CSPAQ12200OutBlock1",
            json!({ "CSPAQ12200InBlock1": { "BalCreTp": "0" } }),
        ),
        Market::Us => (
            US_ACCNO_PATH,
            "COSOQ02701",
            "COSOQ02701OutBlock1",
            json!({ "COSOQ02701InBlock1": { "RecCnt": 1, "CrcyCode": "USD" } }),
        ),
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let obj = match transport
        .post_single_page_read(path, tr_cd, &body, false, deadline)
        .await
    {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let Some(block) = obj.get(block_key).and_then(serde_json::Value::as_object) else {
        return Ok(Observed::Unknown {
            reason: format!("ls_missing_{block_key}"),
        });
    };
    let Ok(actual) = required_str(block, "AcntNo") else {
        return Ok(Observed::Unknown {
            reason: "ls_missing_acnt_no".to_owned(),
        });
    };
    if normalize_account_no(actual) != normalize_account_no(bound) {
        return Ok(Observed::Unknown {
            reason: "ls_token_account_mismatch".to_owned(),
        });
    }
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(Observed::Known(LsAccountVerification {
        provider: Venue::Ls,
        market: scope.market,
        account_no: actual.trim().to_owned(),
        observed_at,
    }))
}

async fn fetch_us_quote_pair<C: Clock + ?Sized>(
    transport: &LsTransport,
    symbol: &str,
    venue: LsUsVenue,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsQuoteSnapshot>, ConnectorError> {
    let exch = venue.as_mkt_code();
    let keysymbol = format!("{exch}{symbol}");
    let q_body = json!({
        "g3101InBlock": {
            "delaygb": "R",
            "keysymbol": keysymbol,
            "exchcd": exch,
            "symbol": symbol,
        }
    });
    let g3101_obj = match transport
        .post_single_page_read(US_MARKET_DATA_PATH, "g3101", &q_body, false, deadline)
        .await
    {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let p_body = json!({
        "g3104InBlock": {
            "delaygb": "R",
            "keysymbol": keysymbol,
            "exchcd": exch,
            "symbol": symbol,
        }
    });
    let g3104_obj = match transport
        .post_single_page_read(US_MARKET_DATA_PATH, "g3104", &p_body, false, deadline)
        .await
    {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_us_quote_pair(
        &g3101_obj,
        &g3104_obj,
        symbol,
        exch,
        observed_at,
    ))
}

enum QuoteTarget {
    Kr(String),
    Us { symbol: String, venue: LsUsVenue },
}

fn validate_quote_instrument(
    transport: &LsTransport,
    scope: &Scope,
    instrument: &Instrument,
) -> Result<QuoteTarget, ConnectorError> {
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    if instrument.market != scope.market {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    if instrument.asset_class != AssetClass::Equity {
        return Err(ConnectorError::unsupported("unsupported_asset_class"));
    }
    match scope.market {
        Market::Kr => {
            if instrument.exchange != "KRX" {
                return Err(ConnectorError::unsupported("unsupported_exchange"));
            }
            if instrument.currency.as_str() != "KRW" {
                return Err(ConnectorError::unsupported("unsupported_currency"));
            }
            let code = normalize_kr_input_symbol(&instrument.symbol)
                .ok_or_else(|| ConnectorError::unsupported("invalid_kr_stock_symbol"))?;
            Ok(QuoteTarget::Kr(code))
        }
        Market::Us => {
            if instrument.currency.as_str() != "USD" {
                return Err(ConnectorError::unsupported("unsupported_currency"));
            }
            if !is_valid_us_symbol(&instrument.symbol) {
                return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
            }
            let req_venue = LsUsVenue::parse_exchange(&instrument.exchange)
                .ok_or_else(|| ConnectorError::unsupported("ls_us_venue_required"))?;
            let venue = resolve_us_venue(transport.us_venue, Some(req_venue))?;
            Ok(QuoteTarget::Us {
                symbol: instrument.symbol.clone(),
                venue,
            })
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}
