//! Meritz overseas market, currency, exchange vendor, and ticker suffix coherence validator.
use serde_json::{Map, Value};

use crate::adapters::meritz::env::MeritzUsVenue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverseasRowScope {
    UsUsd,
    NonUs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverseasMarket {
    Us,
    HongKong,
    Shanghai,
    Shenzhen,
    Japan,
    Australia,
    Singapore,
    London,
    Germany,
    France,
    Canada,
    Vietnam,
    Switzerland,
}

/// Validates overseas market/currency/vendor/suffix metadata and isolates US/USD rows.
///
/// Any internal contradiction (US vendor vs suffix, non-US market vs currency/vendor/suffix,
/// or unrecognized market/suffix) fails closed with `Err(reason)` (`Observed::Unknown`).
pub(crate) fn classify_us_overseas_row(
    row: &Map<String, Value>,
) -> Result<OverseasRowScope, String> {
    let mrkt = row
        .get("ovrs_stck_mrkt_tr_cls_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| "meritz_us_missing_market_code".to_owned())?;
    let crcd = row
        .get("crcd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or_else(|| "meritz_us_missing_currency_code".to_owned())?;

    let (market, mrkt_us_venue) =
        parse_market_code(mrkt).ok_or_else(|| "meritz_overseas_unknown_market_code".to_owned())?;
    if !currency_matches_market(market, crcd) {
        let reason = if market == OverseasMarket::Us {
            "meritz_us_market_currency_mismatch"
        } else {
            "meritz_overseas_market_currency_mismatch"
        };
        return Err(reason.to_owned());
    }

    if market == OverseasMarket::Us {
        check_us_venue_coherence(row, mrkt_us_venue)?;
        Ok(OverseasRowScope::UsUsd)
    } else {
        check_non_us_venue_coherence(row, market)?;
        Ok(OverseasRowScope::NonUs)
    }
}

fn check_us_venue_coherence(
    row: &Map<String, Value>,
    mrkt_venue: Option<MeritzUsVenue>,
) -> Result<(), String> {
    let mut resolved = mrkt_venue;
    if let Some(vndr) = extract_opt_non_empty_str(
        row.get("ovrs_exch_vndr_idno"),
        "meritz_us_invalid_vendor_code",
    )? {
        let v = MeritzUsVenue::parse_order_vendor_code(vndr)
            .ok_or_else(|| "meritz_us_venue_mismatch".to_owned())?;
        merge_us_venue(&mut resolved, v)?;
    }
    if let Some(code) = extract_opt_non_empty_str(
        row.get("mrkt_cls_code"),
        "meritz_overseas_invalid_mrkt_cls_code",
    )? {
        let v = MeritzUsVenue::parse_quote_code(code)
            .ok_or_else(|| "meritz_us_venue_mismatch".to_owned())?;
        merge_us_venue(&mut resolved, v)?;
    }
    if let Some(iscd) = extract_opt_non_empty_str(row.get("iscd"), "meritz_overseas_invalid_iscd")?
    {
        if let Some((head, tail)) = iscd.rsplit_once('.') {
            if head.is_empty() || tail.is_empty() {
                return Err("meritz_overseas_invalid_iscd".to_owned());
            }
            if tail.len() >= 2 {
                let sv = MeritzUsVenue::parse_quote_code(tail)
                    .ok_or_else(|| "meritz_us_conflicting_venue".to_owned())?;
                merge_us_venue(&mut resolved, sv)?;
            }
        }
    }
    Ok(())
}

fn check_non_us_venue_coherence(
    row: &Map<String, Value>,
    market: OverseasMarket,
) -> Result<(), String> {
    if let Some(vndr) = extract_opt_non_empty_str(
        row.get("ovrs_exch_vndr_idno"),
        "meritz_us_invalid_vendor_code",
    )? {
        if MeritzUsVenue::parse_order_vendor_code(vndr).is_some() {
            return Err("meritz_us_venue_mismatch".to_owned());
        }
        match non_us_vendor_market(vndr) {
            Some(vm) if vm == market => {}
            Some(_) => return Err("meritz_overseas_venue_mismatch".to_owned()),
            None => {
                if market_has_known_vendor_codes(market)
                    || !(4..=6).contains(&vndr.len())
                    || !vndr.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err("meritz_overseas_venue_mismatch".to_owned());
                }
            }
        }
    }
    if let Some(code) = extract_opt_non_empty_str(
        row.get("mrkt_cls_code"),
        "meritz_overseas_invalid_mrkt_cls_code",
    )? {
        if MeritzUsVenue::parse_quote_code(code).is_some() {
            return Err("meritz_us_venue_mismatch".to_owned());
        }
        if non_us_suffix_market(code) != Some(market) {
            return Err("meritz_overseas_venue_mismatch".to_owned());
        }
    }
    if let Some(iscd) = extract_opt_non_empty_str(row.get("iscd"), "meritz_overseas_invalid_iscd")?
    {
        if let Some((head, tail)) = iscd.rsplit_once('.') {
            if head.is_empty() || tail.is_empty() {
                return Err("meritz_overseas_invalid_iscd".to_owned());
            }
            if tail.len() >= 2 {
                if MeritzUsVenue::parse_quote_code(tail).is_some() {
                    return Err("meritz_us_venue_mismatch".to_owned());
                }
                if non_us_suffix_market(tail) != Some(market) {
                    return Err("meritz_overseas_venue_mismatch".to_owned());
                }
            }
        }
    }
    Ok(())
}

fn merge_us_venue(resolved: &mut Option<MeritzUsVenue>, next: MeritzUsVenue) -> Result<(), String> {
    if resolved.is_some_and(|prev| prev != next) {
        return Err("meritz_us_venue_mismatch".to_owned());
    }
    *resolved = Some(next);
    Ok(())
}

fn extract_opt_non_empty_str<'a>(
    raw: Option<&'a Value>,
    err: &str,
) -> Result<Option<&'a str>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(err.to_owned())
        }
    }
}

fn parse_market_code(code: &str) -> Option<(OverseasMarket, Option<MeritzUsVenue>)> {
    match code {
        "01" => Some((OverseasMarket::Us, None)),
        "0321" | "NY" => Some((OverseasMarket::Us, Some(MeritzUsVenue::Nyse))),
        "0537" | "OQ" => Some((OverseasMarket::Us, Some(MeritzUsVenue::Nasdaq))),
        "0066" | "AX" => Some((OverseasMarket::Us, Some(MeritzUsVenue::Amex))),
        "02" | "HK" | "0104" => Some((OverseasMarket::HongKong, None)),
        "03" | "SH" | "0215" => Some((OverseasMarket::Shanghai, None)),
        "04" | "SZ" | "0214" => Some((OverseasMarket::Shenzhen, None)),
        "05" | "JP" | "0106" | "0107" | "0112" => Some((OverseasMarket::Japan, None)),
        "06" | "AU" => Some((OverseasMarket::Australia, None)),
        "07" | "SG" => Some((OverseasMarket::Singapore, None)),
        "08" | "LN" | "UK" | "GB" => Some((OverseasMarket::London, None)),
        "10" | "DE" => Some((OverseasMarket::Germany, None)),
        "12" | "FR" => Some((OverseasMarket::France, None)),
        "21" | "CA" => Some((OverseasMarket::Canada, None)),
        "24" | "VN" | "0770" | "0771" => Some((OverseasMarket::Vietnam, None)),
        "26" | "CH" => Some((OverseasMarket::Switzerland, None)),
        _ => None,
    }
}

fn currency_matches_market(market: OverseasMarket, crcd: &str) -> bool {
    match market {
        OverseasMarket::Us => crcd == "USD",
        OverseasMarket::HongKong => crcd == "HKD",
        OverseasMarket::Shanghai | OverseasMarket::Shenzhen => matches!(crcd, "CNY" | "CNH"),
        OverseasMarket::Japan => crcd == "JPY",
        OverseasMarket::Australia => crcd == "AUD",
        OverseasMarket::Singapore => crcd == "SGD",
        OverseasMarket::London => crcd == "GBP",
        OverseasMarket::Germany | OverseasMarket::France => crcd == "EUR",
        OverseasMarket::Canada => crcd == "CAD",
        OverseasMarket::Vietnam => crcd == "VND",
        OverseasMarket::Switzerland => crcd == "CHF",
    }
}

fn non_us_vendor_market(vndr: &str) -> Option<OverseasMarket> {
    match vndr {
        "0104" => Some(OverseasMarket::HongKong),
        "0215" => Some(OverseasMarket::Shanghai),
        "0214" => Some(OverseasMarket::Shenzhen),
        "0106" | "0107" | "0112" => Some(OverseasMarket::Japan),
        "0770" | "0771" => Some(OverseasMarket::Vietnam),
        _ => None,
    }
}

fn market_has_known_vendor_codes(market: OverseasMarket) -> bool {
    matches!(
        market,
        OverseasMarket::HongKong
            | OverseasMarket::Shanghai
            | OverseasMarket::Shenzhen
            | OverseasMarket::Japan
            | OverseasMarket::Vietnam
    )
}

fn non_us_suffix_market(suffix: &str) -> Option<OverseasMarket> {
    match suffix {
        "HK" => Some(OverseasMarket::HongKong),
        "SH" | "SS" => Some(OverseasMarket::Shanghai),
        "SZ" => Some(OverseasMarket::Shenzhen),
        "JP" | "TK" | "OS" => Some(OverseasMarket::Japan),
        "AU" => Some(OverseasMarket::Australia),
        "SG" | "SI" => Some(OverseasMarket::Singapore),
        "LN" | "UK" | "GB" => Some(OverseasMarket::London),
        "DE" | "GR" | "XE" => Some(OverseasMarket::Germany),
        "FR" | "PA" => Some(OverseasMarket::France),
        "CA" | "TO" => Some(OverseasMarket::Canada),
        "VN" | "HM" | "HN" => Some(OverseasMarket::Vietnam),
        "CH" | "SW" => Some(OverseasMarket::Switzerland),
        _ => None,
    }
}
