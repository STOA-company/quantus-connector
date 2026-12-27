//! KB header IP/MAC, symbol normalization, order number, and KST/US-Eastern trading date helpers.
use std::net::Ipv4Addr;

use qb_types::time::UtcInstant;

use crate::core::{ConnectorError, Market};

const KST_OFFSET_SECS: i64 = 9 * 3600;
const EST_OFFSET_SECS: i64 = -5 * 3600;
const EDT_OFFSET_SECS: i64 = -4 * 3600;
const SECS_PER_DAY: i64 = 86_400;

/// Validates strict IPv4 string for KB `dataHeader.ipAddr`.
pub(crate) fn validate_header_ip(raw: &str) -> Result<String, ConnectorError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err(ConnectorError::invalid_config("kb_invalid_header_ip"));
    }
    let ip: Ipv4Addr = trimmed
        .parse()
        .map_err(|_| ConnectorError::invalid_config("kb_invalid_header_ip"))?;
    Ok(ip.to_string())
}

/// Validates KB `dataHeader.macAddr` (`XX:XX:XX:XX:XX:XX` uppercase/lowercase hex).
pub(crate) fn validate_header_mac(raw: &str) -> Result<String, ConnectorError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 17 {
        return Err(ConnectorError::invalid_config("kb_invalid_header_mac"));
    }
    for (idx, b) in bytes.iter().enumerate() {
        if idx % 3 == 2 {
            if *b != b':' {
                return Err(ConnectorError::invalid_config("kb_invalid_header_mac"));
            }
        } else if !b.is_ascii_hexdigit() {
            return Err(ConnectorError::invalid_config("kb_invalid_header_mac"));
        }
    }
    Ok(raw.to_ascii_uppercase())
}

/// Normalizes a KR equity symbol (`"A005930"` -> `"005930"`, 6 chars `[0-9A-Z]{6}`) or US symbol (`1..=12`).
/// Rejects any `\r`/`\n`/control byte verbatim (never silently strips newlines).
pub(crate) fn normalize_kb_symbol(market: Market, raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    match market {
        Market::Kr => {
            let trimmed = raw.trim();
            let stripped = if trimmed.len() == 7 {
                trimmed.strip_prefix('A').unwrap_or(trimmed)
            } else {
                trimmed
            };
            if stripped.len() == 6
                && stripped
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
            {
                Some(stripped.to_owned())
            } else {
                None
            }
        }
        Market::Us => {
            let trimmed = raw.trim();
            let bytes = trimmed.as_bytes();
            if bytes.is_empty() || bytes.len() > 12 {
                return None;
            }
            let first = *bytes.first()?;
            if !first.is_ascii_uppercase() {
                return None;
            }
            if bytes
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'.')
            {
                Some(trimmed.to_owned())
            } else {
                None
            }
        }
        Market::Crypto => None,
    }
}

/// Validates a KB order number (`1..=10` ASCII digits, non-zero; preserves leading zeros verbatim).
pub(crate) fn is_valid_kb_order_no(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 10
        && value.bytes().all(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b != b'0')
}

/// Validates an 8-digit `YYYYMMDD` trading calendar date.
pub(crate) fn validate_order_date(raw: &str) -> Result<String, ConnectorError> {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConnectorError::invalid_config("kb_invalid_order_date"));
    }
    let parse_part = |range: std::ops::Range<usize>| -> Result<i64, ConnectorError> {
        raw.get(range)
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or_else(|| ConnectorError::invalid_config("kb_invalid_order_date"))
    };
    let year = parse_part(0..4)?;
    let month = parse_part(4..6)?;
    let day = parse_part(6..8)?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return Err(ConnectorError::invalid_config("kb_invalid_order_date"));
    }
    Ok(raw.to_owned())
}

/// Formats `instant` as KST (`Asia/Seoul`) or US Eastern (`America/New_York`) `YYYYMMDD`.
pub(crate) fn kb_ledger_date(
    market: Market,
    override_date: Option<&str>,
    instant: UtcInstant,
) -> String {
    if let Some(date) = override_date {
        return date.to_owned();
    }
    let utc_secs = instant.utc().unix_timestamp();
    let offset = match market {
        Market::Kr => KST_OFFSET_SECS,
        Market::Us | Market::Crypto => us_eastern_offset_secs(utc_secs),
    };
    let local_days = (utc_secs + offset).div_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(local_days);
    format!("{year:04}{month:02}{day:02}")
}

fn us_eastern_offset_secs(utc_secs: i64) -> i64 {
    let (year, _, _) = civil_from_days(utc_secs.div_euclid(SECS_PER_DAY));
    let dst_start_day = nth_sunday(year, 3, 2);
    let dst_end_day = nth_sunday(year, 11, 1);
    let dst_start_utc = dst_start_day * SECS_PER_DAY + 7 * 3600;
    let dst_end_utc = dst_end_day * SECS_PER_DAY + 6 * 3600;
    if utc_secs >= dst_start_utc && utc_secs < dst_end_utc {
        EDT_OFFSET_SECS
    } else {
        EST_OFFSET_SECS
    }
}

fn nth_sunday(year: i64, month: i64, nth: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let weekday = (first + 4).rem_euclid(7);
    let offset = (7 - weekday) % 7;
    first + offset + (nth - 1) * 7
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(unix_days: i64) -> (i64, i64, i64) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
