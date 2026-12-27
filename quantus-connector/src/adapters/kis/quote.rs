//! KIS domestic stock current price and fail-closed trading halt judgement (`GET inquire-price`).
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Price,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::kis::{
        wire::{
            is_valid_kr_symbol, parse_kis_envelope, parse_optional_positive_price,
            validate_mock_scope, KisTransport,
        },
        KisHaltStatus,
    },
    core::{
        parse_strict_decimal, AssetClass, ConnectorError, Instrument, Market, Product, Quote,
        Scope, Venue,
    },
};

const KR_PRICE_PATH: &str = "/uapi/domestic-stock/v1/quotations/inquire-price";
const KR_PRICE_TR_ID: &str = "FHKST01010100";

/// Domestic KR quote paired with fail-closed halt judgement from `temp_stop_yn` and `iscd_stat_cls_code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisKrQuoteSnapshot {
    pub quote: Quote,
    pub halt_status: KisHaltStatus,
    pub temp_stop_yn: Option<String>,
    pub iscd_stat_cls_code: Option<String>,
    pub prev_close: Option<Price>,
    pub limit_up: Option<Price>,
    pub limit_down: Option<Price>,
    pub observed_at: UtcInstant,
}

impl KisKrQuoteSnapshot {
    /// Returns `true` only when every observed halt signal affirms normal trading.
    pub fn is_tradable(&self) -> bool {
        self.halt_status == KisHaltStatus::Trading
    }
}

pub(crate) async fn fetch_kr_quote<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    match fetch_kr_quote_with_halt(transport, scope, instrument, None, clock, deadline).await? {
        Observed::Known(snapshot) => Ok(Observed::Known(snapshot.quote)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_kr_quote_with_halt<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    instrument: &Instrument,
    halt_notice: Option<bool>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisKrQuoteSnapshot>, ConnectorError> {
    validate_kr_quote_input(scope, instrument)?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let target = format!(
        "{KR_PRICE_PATH}?FID_COND_MRKT_DIV_CODE=J&FID_INPUT_ISCD={}",
        instrument.symbol
    );
    let resp = match transport
        .send_get(&target, KR_PRICE_TR_ID, None, deadline)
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
    Ok(parse_kr_quote_output(
        &envelope,
        &instrument.symbol,
        halt_notice,
        observed_at,
    ))
}

fn validate_kr_quote_input(scope: &Scope, instrument: &Instrument) -> Result<(), ConnectorError> {
    validate_mock_scope(scope, Market::Kr)?;
    if instrument.market != Market::Kr {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    if instrument.asset_class != AssetClass::Equity {
        return Err(ConnectorError::unsupported("unsupported_asset_class"));
    }
    if instrument.exchange != "KRX" {
        return Err(ConnectorError::unsupported("unsupported_exchange"));
    }
    if instrument.currency.as_str() != "KRW" {
        return Err(ConnectorError::unsupported("unsupported_currency"));
    }
    if !is_valid_kr_symbol(&instrument.symbol) {
        return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
    }
    Ok(())
}

fn parse_kr_quote_output(
    envelope: &serde_json::Map<String, Value>,
    symbol: &str,
    halt_notice: Option<bool>,
    observed_at: UtcInstant,
) -> Observed<KisKrQuoteSnapshot> {
    let Some(output) = envelope.get("output").and_then(Value::as_object) else {
        return Observed::Unknown {
            reason: "kis_quote_missing_output".to_owned(),
        };
    };
    let Ok(krw) = Currency::new("KRW") else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let price = match parse_positive_krw_price(output.get("stck_prpr"), &krw) {
        Ok(price) => price,
        Err(reason) => return Observed::Unknown { reason },
    };
    let prev_close = match parse_optional_positive_price(output.get("stck_sdpr"), &krw, "stck_sdpr")
    {
        Ok(val) => val,
        Err(reason) => return Observed::Unknown { reason },
    };
    let limit_up = match parse_optional_positive_price(output.get("stck_mxpr"), &krw, "stck_mxpr") {
        Ok(val) => val,
        Err(reason) => return Observed::Unknown { reason },
    };
    let limit_down = match parse_optional_positive_price(output.get("stck_llam"), &krw, "stck_llam")
    {
        Ok(val) => val,
        Err(reason) => return Observed::Unknown { reason },
    };

    let raw_temp = output.get("temp_stop_yn");
    let raw_stat = output.get("iscd_stat_cls_code");
    let halt_status = evaluate_kr_halt_state(raw_temp, raw_stat, halt_notice);

    Observed::Known(KisKrQuoteSnapshot {
        quote: Quote {
            provider: Venue::Kis,
            market: Market::Kr,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price,
            observed_at,
        },
        halt_status,
        temp_stop_yn: raw_signal_text(raw_temp),
        iscd_stat_cls_code: raw_signal_text(raw_stat),
        prev_close,
        limit_up,
        limit_down,
        observed_at,
    })
}

fn parse_positive_krw_price(raw: Option<&Value>, krw: &Currency) -> Result<Price, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "kis_quote_missing_stck_prpr".to_owned())?;
    let dec = parse_strict_decimal(text).ok_or_else(|| "kis_quote_invalid_stck_prpr".to_owned())?;
    if dec <= Decimal::ZERO {
        return Err("kis_quote_non_positive_stck_prpr".to_owned());
    }
    Price::parse(&dec.normalize().to_string(), krw.clone())
        .map_err(|_| "kis_quote_invalid_stck_prpr".to_owned())
}

/// Evaluates KR trading halt status fail-closed from `temp_stop_yn`, `iscd_stat_cls_code`, and optional notice.
///
/// - Any affirmed halt (`temp_stop_yn == "Y"/true`, `iscd_stat_cls_code == "58"`, or `halt_notice == Some(true)`)
///   always wins and returns [`KisHaltStatus::Halted`].
/// - Only when BOTH `temp_stop_yn == "N"/false` AND `iscd_stat_cls_code == "00"` are present and
///   valid does this return [`KisHaltStatus::Trading`].
/// - Unverified codes (`51`, `52`, `53`, `54`, `55`, `57`, `59`, `99`, blank, etc.), missing/null
///   fields, or unreadable flags always remain [`KisHaltStatus::Unknown`] (even if `halt_notice == Some(false)`).
pub(crate) fn evaluate_kr_halt_state(
    temp_stop_yn: Option<&Value>,
    iscd_stat_cls_code: Option<&Value>,
    halt_notice: Option<bool>,
) -> KisHaltStatus {
    let temp = temp_stop_yn
        .filter(|v| !v.is_null())
        .map_or(KisHaltStatus::Unknown, parse_temp_stop_signal);
    let stat = iscd_stat_cls_code
        .filter(|v| !v.is_null())
        .map_or(KisHaltStatus::Unknown, parse_status_code_signal);

    if halt_notice == Some(true) || temp == KisHaltStatus::Halted || stat == KisHaltStatus::Halted {
        return KisHaltStatus::Halted;
    }
    if temp == KisHaltStatus::Trading && stat == KisHaltStatus::Trading {
        return KisHaltStatus::Trading;
    }
    KisHaltStatus::Unknown
}

fn parse_temp_stop_signal(val: &Value) -> KisHaltStatus {
    match val {
        Value::Bool(true) => KisHaltStatus::Halted,
        Value::Bool(false) => KisHaltStatus::Trading,
        Value::String(s) => match s.trim() {
            "Y" | "y" => KisHaltStatus::Halted,
            "N" | "n" => KisHaltStatus::Trading,
            _ => KisHaltStatus::Unknown,
        },
        Value::Null | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            KisHaltStatus::Unknown
        }
    }
}

fn parse_status_code_signal(val: &Value) -> KisHaltStatus {
    let Value::String(s) = val else {
        return KisHaltStatus::Unknown;
    };
    match s.trim() {
        "58" => KisHaltStatus::Halted,
        "00" => KisHaltStatus::Trading,
        _ => KisHaltStatus::Unknown,
    }
}

fn raw_signal_text(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Bool(true)) => Some("Y".to_owned()),
        Some(Value::Bool(false)) => Some("N".to_owned()),
        None | Some(Value::Null | Value::Number(_) | Value::Array(_) | Value::Object(_)) => None,
    }
}
