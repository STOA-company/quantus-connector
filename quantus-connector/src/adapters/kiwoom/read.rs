//! Kiwoom read-only quote & balance dispatchers plus KR `ka10001`/`ka10004`/`kt00001` queries.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Price,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    adapters::kiwoom::{
        env::{validate_kiwoom_read_scope, validate_kr_exchange},
        http::KiwoomTransport,
        parse::{
            decimal_to_money, decimal_to_price, normalize_kr_input_symbol, normalize_kr_symbol,
            parse_kr_cash_clamped, parse_optional_signed_price, parse_positive_signed_price,
            parse_signed_magnitude_decimal,
        },
        read_kr_list::{fetch_kr_open_orders, fetch_kr_positions},
        read_us::{fetch_us_balances, fetch_us_positions, fetch_us_quote_snapshot},
        read_us_orders::fetch_us_open_orders,
        types::{
            KiwoomOpenOrdersSnapshot, KiwoomPositionQueryType, KiwoomPositionsSnapshot,
            KiwoomQuoteSnapshot, KiwoomTradingStatus,
        },
    },
    core::{
        AssetBalance, AssetClass, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError,
        Instrument, Market, Product, Quote, Scope, Venue,
    },
};

const KR_STKINFO_PATH: &str = "/api/dostk/stkinfo";
const KR_MRKCOND_PATH: &str = "/api/dostk/mrkcond";
const KR_ACNT_PATH: &str = "/api/dostk/acnt";

pub(crate) async fn fetch_quote<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    match fetch_quote_snapshot(transport, scope, instrument, clock, deadline).await? {
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
        Observed::Known(snap) => {
            if scope.market == Market::Us && snap.trading_status != KiwoomTradingStatus::Normal {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_us_trading_suspended_or_unconfirmed".to_owned(),
                });
            }
            Ok(Observed::Known(snap.quote))
        }
    }
}

pub(crate) async fn fetch_quote_snapshot<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomQuoteSnapshot>, ConnectorError> {
    validate_kiwoom_read_scope(scope)?;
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
        Market::Kr => fetch_kr_quote_snapshot(transport, instrument, clock, deadline).await,
        Market::Us => fetch_us_quote_snapshot(transport, instrument, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_balances<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_kiwoom_read_scope(scope)?;
    match scope.market {
        Market::Kr => fetch_kr_balances(transport, clock, deadline).await,
        Market::Us => fetch_us_balances(transport, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_positions<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    query_type: Option<KiwoomPositionQueryType>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomPositionsSnapshot>, ConnectorError> {
    validate_kiwoom_read_scope(scope)?;
    match scope.market {
        Market::Kr => fetch_kr_positions(transport, query_type, clock, deadline).await,
        Market::Us => fetch_us_positions(transport, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_open_orders<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
    validate_kiwoom_read_scope(scope)?;
    match scope.market {
        Market::Kr => fetch_kr_open_orders(transport, symbol, clock, deadline).await,
        Market::Us => fetch_us_open_orders(transport, symbol, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_quote_snapshot<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomQuoteSnapshot>, ConnectorError> {
    validate_kr_exchange(&instrument.exchange)?;
    if instrument.currency.as_str() != "KRW" {
        return Err(ConnectorError::unsupported("unsupported_currency"));
    }
    let Some(code) = normalize_kr_input_symbol(&instrument.symbol) else {
        return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
    };
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = json!({ "stk_cd": code });
    let (basic, _) = match transport
        .post_read_object(KR_STKINFO_PATH, "ka10001", &body, None, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let now_book = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let (book, _) = match transport
        .post_read_object(KR_MRKCOND_PATH, "ka10004", &body, None, now_book, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_kr_quote_pair(&code, &basic, &book, observed_at))
}

fn parse_kr_quote_pair(
    code: &str,
    basic: &serde_json::Map<String, Value>,
    book: &serde_json::Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<KiwoomQuoteSnapshot> {
    if let Some(echo) = basic.get("stk_cd").filter(|value| !value.is_null()) {
        if echo.as_str().and_then(normalize_kr_symbol).as_deref() != Some(code) {
            return Observed::Unknown {
                reason: "kiwoom_kr_quote_symbol_mismatch".to_owned(),
            };
        }
    }
    let Ok(krw) = Currency::new("KRW") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let price = match parse_positive_signed_price(basic.get("cur_prc"), &krw, "cur_prc") {
        Ok(p) => p,
        Err(reason) => return Observed::Unknown { reason },
    };
    let prev_close = match parse_optional_signed_price(basic.get("base_pric"), &krw, "base_pric") {
        Ok(p) => p,
        Err(reason) => return Observed::Unknown { reason },
    };
    let (bid, ask) = match parse_optional_book_pair(
        book.get("buy_fpr_bid"),
        book.get("sel_fpr_bid"),
        &krw,
        "buy_fpr_bid",
        "sel_fpr_bid",
    ) {
        Ok(pair) => pair,
        Err(reason) => return Observed::Unknown { reason },
    };
    Observed::Known(KiwoomQuoteSnapshot {
        quote: Quote {
            provider: Venue::Kiwoom,
            market: Market::Kr,
            product: Product::Spot,
            symbol: code.to_owned(),
            price,
            observed_at,
        },
        bid,
        ask,
        prev_close,
        trading_status: KiwoomTradingStatus::SuspendedOrUnknown,
    })
}

pub(crate) fn parse_optional_book_pair(
    raw_bid: Option<&Value>,
    raw_ask: Option<&Value>,
    currency: &Currency,
    bid_field: &str,
    ask_field: &str,
) -> Result<(Option<Price>, Option<Price>), String> {
    let bid_dec = parse_optional_positive_dec(raw_bid, bid_field)?;
    let ask_dec = parse_optional_positive_dec(raw_ask, ask_field)?;
    if let (Some(b), Some(a)) = (bid_dec, ask_dec) {
        if b > a {
            return Ok((None, None));
        }
    }
    let bid = match bid_dec {
        Some(d) => Some(decimal_to_price(d, currency, bid_field)?),
        None => None,
    };
    let ask = match ask_dec {
        Some(d) => Some(decimal_to_price(d, currency, ask_field)?),
        None => None,
    };
    Ok((bid, ask))
}

fn parse_optional_positive_dec(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let text = val
        .as_str()
        .map(str::trim)
        .ok_or_else(|| format!("kiwoom_non_string_{field}"))?;
    if text.is_empty() {
        return Ok(None);
    }
    let dec = parse_signed_magnitude_decimal(Some(val), field)?;
    Ok((!dec.is_zero()).then_some(dec))
}

async fn fetch_kr_balances<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    fetch_kr_cash(transport, clock, deadline).await
}

async fn fetch_kr_cash<C: Clock + ?Sized>(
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
    let body = json!({ "qry_tp": "2" });
    let (obj, _) = match transport
        .post_read_object(KR_ACNT_PATH, "kt00001", &body, None, now, deadline)
        .await
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_kr_cash_observation(&obj, observed_at))
}

fn parse_kr_cash_observation(
    obj: &serde_json::Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let ord_alow = match parse_kr_cash_clamped(obj.get("ord_alow_amt"), "ord_alow_amt") {
        Ok(v) => v,
        Err(reason) => return Observed::Unknown { reason },
    };
    let entr = match parse_kr_cash_clamped(obj.get("entr"), "entr") {
        Ok(v) => v,
        Err(reason) => return Observed::Unknown { reason },
    };
    let stk100 = match parse_kr_cash_clamped(obj.get("100stk_ord_alow_amt"), "100stk_ord_alow_amt")
    {
        Ok(v) => v,
        Err(reason) => return Observed::Unknown { reason },
    };
    let d2_entra = match parse_kr_cash_clamped(obj.get("d2_entra"), "d2_entra") {
        Ok(v) => v,
        Err(reason) => return Observed::Unknown { reason },
    };
    let free_dec = ord_alow.min(entr).min(stk100).min(d2_entra);
    let locked_dec = entr.checked_sub(free_dec).unwrap_or(Decimal::ZERO);
    let Ok(krw) = Currency::new("KRW") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let (Ok(free), Ok(locked)) = (
        decimal_to_money(free_dec, &krw, "free"),
        decimal_to_money(locked_dec, &krw, "locked"),
    ) else {
        return Observed::Unknown {
            reason: "kiwoom_kr_cash_money_parse_failed".to_owned(),
        };
    };
    Observed::Known(BalanceSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Kr,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: krw,
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}
