//! NH read-only account verification (`/n2/acctinfo`) and KR/US current price quotes.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed,
};
use serde::Serialize;

use crate::{
    adapters::nh::{
        env::{validate_nh_read_scope, NhKrVenue},
        http::NhTransport,
        json::{NhJson, NhJsonObject},
        read_parse::{
            currency_for_market, decimal_to_price, normalize_input_symbol, normalize_kr_symbol,
            parse_optional_positive_decimal, parse_positive_decimal,
        },
        types::NhQuoteSnapshot,
    },
    core::{AssetClass, ConnectorError, Instrument, Market, Product, Quote, Scope, Venue},
};

const ACCTINFO_PATH: &str = "/n2/acctinfo";
const KR_QUOTE_PATH: &str = "/krstock/quote/v1/currentPrice";
const US_QUOTE_PATH: &str = "/gbstock/quote/v1/current";

#[derive(Serialize)]
struct EmptyInput {}

#[derive(Serialize)]
struct KrQuoteInput<'a> {
    market_cd: &'static str,
    iem_cd: &'a str,
}

#[derive(Serialize)]
struct UsQuoteInput<'a> {
    iem_cd: &'a str,
}

/// Verifies NH account ownership and mock `acct_type == "03"` via `POST /n2/acctinfo`.
pub(crate) async fn verify_account<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<String>, ConnectorError> {
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let (obj, _) = match transport
        .post_single_read(true, ACCTINFO_PATH, &EmptyInput {}, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let rows = match obj.get("Output_0") {
        Some(NhJson::Array(arr)) => arr.iter().collect::<Vec<_>>(),
        Some(val @ NhJson::Object(_)) => vec![val],
        Some(_) | None => {
            return Ok(Observed::Unknown {
                reason: "nh_acctinfo_missing_output_0".to_owned(),
            });
        }
    };
    for item in rows {
        let Some(row) = item.as_object() else {
            return Ok(Observed::Unknown {
                reason: "nh_acctinfo_invalid_row".to_owned(),
            });
        };
        if row.get("acct_no").and_then(NhJson::as_str) == Some(transport.account_no()) {
            let Some(acct_type) = row.get("acct_type").and_then(NhJson::as_str) else {
                return Ok(Observed::Unknown {
                    reason: "nh_acctinfo_missing_acct_type".to_owned(),
                });
            };
            if acct_type != transport.acct_type {
                return Ok(Observed::Unknown {
                    reason: "nh_acctinfo_acct_type_mismatch".to_owned(),
                });
            }
            return Ok(Observed::Known(acct_type.to_owned()));
        }
    }
    Ok(Observed::Unknown {
        reason: "nh_acctinfo_account_absent".to_owned(),
    })
}

/// Queries a single NH KR or US quote returning the unified [`Quote`].
pub(crate) async fn quote<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    match quote_snapshot(transport, scope, instrument, clock, deadline).await? {
        Observed::Known(snap) => Ok(Observed::Known(snap.quote)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

/// Queries a single NH KR (`/krstock/quote/v1/currentPrice`) or US (`/gbstock/quote/v1/current`)
/// quote snapshot with crossed bid/ask cleared to `None`.
pub(crate) async fn quote_snapshot<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhQuoteSnapshot>, ConnectorError> {
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    let (norm_symbol, currency) = validate_quote_instrument(scope, instrument)?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    match scope.market {
        Market::Kr => fetch_kr_quote(transport, &norm_symbol, &currency, now, deadline).await,
        Market::Us => fetch_us_quote(transport, &norm_symbol, &currency, now, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn validate_quote_instrument(
    scope: &Scope,
    instrument: &Instrument,
) -> Result<(String, Currency), ConnectorError> {
    if instrument.asset_class != AssetClass::Equity {
        return Err(ConnectorError::unsupported("unsupported_asset_class"));
    }
    if instrument.market != scope.market || instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("instrument_scope_mismatch"));
    }
    let expected_ccy = currency_for_market(scope.market).map_err(ConnectorError::invalid_config)?;
    if instrument.currency != expected_ccy {
        return Err(ConnectorError::unsupported("currency_mismatch"));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &instrument.symbol)
        .ok_or_else(|| ConnectorError::unsupported("nh_invalid_symbol"))?;
    Ok((norm_symbol, expected_ccy))
}

async fn fetch_kr_quote(
    transport: &NhTransport,
    symbol: &str,
    currency: &Currency,
    now: UtcInstant,
    deadline: Deadline,
) -> Result<Observed<NhQuoteSnapshot>, ConnectorError> {
    let input = KrQuoteInput {
        market_cd: transport.kr_venue.as_wire_str(),
        iem_cd: symbol,
    };
    let (obj, _) = match transport
        .post_single_read(true, KR_QUOTE_PATH, &input, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let Some(row) = obj.get("Output_0").and_then(NhJson::as_object) else {
        return Ok(Observed::Unknown {
            reason: "nh_kr_quote_missing_output_0".to_owned(),
        });
    };
    if let Some(echo) = row.get("iem_cd").filter(|value| !value.is_null()) {
        if echo.as_str().and_then(normalize_kr_symbol).as_deref() != Some(symbol) {
            return Ok(Observed::Unknown {
                reason: "nh_kr_quote_symbol_mismatch".to_owned(),
            });
        }
    }
    match parse_kr_quote_row(row, symbol, currency, transport.kr_venue, now) {
        Ok(snap) => Ok(Observed::Known(snap)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn parse_kr_quote_row(
    row: &NhJsonObject,
    symbol: &str,
    currency: &Currency,
    kr_venue: NhKrVenue,
    observed_at: UtcInstant,
) -> Result<NhQuoteSnapshot, String> {
    let last_dec = parse_positive_decimal(row.get("stck_prpr"), "stck_prpr")?;
    let mut bid_dec = parse_optional_positive_decimal(row.get("bidp"), "bidp")?;
    let mut ask_dec = parse_optional_positive_decimal(row.get("askp"), "askp")?;
    if let (Some(b), Some(a)) = (bid_dec, ask_dec) {
        if b > a {
            bid_dec = None;
            ask_dec = None;
        }
    }
    let prev_dec = parse_optional_positive_decimal(row.get("stck_prdy_clpr"), "stck_prdy_clpr")?;
    let up_dec = parse_optional_positive_decimal(row.get("stck_mxpr"), "stck_mxpr")?;
    let down_dec = parse_optional_positive_decimal(row.get("stck_llam"), "stck_llam")?;
    let (limit_up, limit_down) = match (up_dec, down_dec) {
        (Some(u), Some(d)) => {
            if last_dec < d || last_dec > u || prev_dec.is_some_and(|p| p < d || p > u) {
                return Err("nh_kr_quote_band_violation".to_owned());
            }
            (
                Some(decimal_to_price(u, currency, "stck_mxpr")?),
                Some(decimal_to_price(d, currency, "stck_llam")?),
            )
        }
        _ => (None, None),
    };
    Ok(NhQuoteSnapshot {
        quote: Quote {
            provider: Venue::Nh,
            market: Market::Kr,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price: decimal_to_price(last_dec, currency, "stck_prpr")?,
            observed_at,
        },
        bid: bid_dec
            .map(|d| decimal_to_price(d, currency, "bidp"))
            .transpose()?,
        ask: ask_dec
            .map(|d| decimal_to_price(d, currency, "askp"))
            .transpose()?,
        prev_close: prev_dec
            .map(|d| decimal_to_price(d, currency, "stck_prdy_clpr"))
            .transpose()?,
        limit_up,
        limit_down,
        kr_venue: Some(kr_venue),
    })
}

async fn fetch_us_quote(
    transport: &NhTransport,
    symbol: &str,
    currency: &Currency,
    now: UtcInstant,
    deadline: Deadline,
) -> Result<Observed<NhQuoteSnapshot>, ConnectorError> {
    let input = UsQuoteInput { iem_cd: symbol };
    let (obj, _) = match transport
        .post_single_read(true, US_QUOTE_PATH, &input, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let Some(row) = obj.get("Output_0").and_then(NhJson::as_object) else {
        return Ok(Observed::Unknown {
            reason: "nh_us_quote_missing_output_0".to_owned(),
        });
    };
    if row.get("iem_cd").and_then(NhJson::as_str) != Some(symbol) {
        return Ok(Observed::Unknown {
            reason: "nh_us_quote_symbol_mismatch".to_owned(),
        });
    }
    match parse_us_quote_row(row, symbol, currency, now) {
        Ok(snap) => Ok(Observed::Known(snap)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn parse_us_quote_row(
    row: &NhJsonObject,
    symbol: &str,
    currency: &Currency,
    observed_at: UtcInstant,
) -> Result<NhQuoteSnapshot, String> {
    let last_dec = parse_positive_decimal(row.get("trdprc"), "trdprc")?;
    let mut bid_dec = parse_optional_positive_decimal(row.get("best_bid1"), "best_bid1")?;
    let mut ask_dec = parse_optional_positive_decimal(row.get("best_ask1"), "best_ask1")?;
    if let (Some(b), Some(a)) = (bid_dec, ask_dec) {
        if b > a {
            bid_dec = None;
            ask_dec = None;
        }
    }
    let prev_dec = parse_optional_positive_decimal(row.get("hst_trdprc"), "hst_trdprc")?;
    Ok(NhQuoteSnapshot {
        quote: Quote {
            provider: Venue::Nh,
            market: Market::Us,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price: decimal_to_price(last_dec, currency, "trdprc")?,
            observed_at,
        },
        bid: bid_dec
            .map(|d| decimal_to_price(d, currency, "best_bid1"))
            .transpose()?,
        ask: ask_dec
            .map(|d| decimal_to_price(d, currency, "best_ask1"))
            .transpose()?,
        prev_close: prev_dec
            .map(|d| decimal_to_price(d, currency, "hst_trdprc"))
            .transpose()?,
        limit_up: None,
        limit_down: None,
        kr_venue: None,
    })
}
