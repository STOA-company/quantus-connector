//! Strict duplicate-key-rejecting JSON parser and HTTP response/cookie helpers for GRVT.
use std::fmt;

use qb_http_client::header::{HeaderMap, HeaderName, RETRY_AFTER, SET_COOKIE};
use qb_types::{
    time::{Clock, SystemClock, UtcInstant},
    Secret,
};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::{
    adapters::grvt::{
        errors::{grvt_classify_error, GrvtApiError, GrvtErrorKind},
        http::GrvtHttpError,
    },
    core::is_clean_text,
};

pub(crate) const ACCOUNT_ID_HEADER: HeaderName = HeaderName::from_static("x-grvt-account-id");

pub(crate) struct GrvtSession {
    pub(crate) cookie: Secret<String>,
    pub(crate) account_id: Secret<String>,
}

pub(crate) fn extract_session(headers: &HeaderMap) -> Result<GrvtSession, GrvtHttpError> {
    let now = SystemClock.now().map_err(|_| auth_missing_error())?;
    extract_session_at(headers, now)
}

pub(crate) fn extract_session_at(
    headers: &HeaderMap,
    now: UtcInstant,
) -> Result<GrvtSession, GrvtHttpError> {
    let cookie = extract_gravity_cookie(headers, now).ok_or_else(auth_missing_error)?;
    let account = headers
        .get(ACCOUNT_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| is_clean_text(v))
        .ok_or_else(auth_missing_error)?;
    Ok(GrvtSession {
        cookie: Secret::new(cookie),
        account_id: Secret::new(account.to_owned()),
    })
}

fn auth_missing_error() -> GrvtHttpError {
    GrvtHttpError::Api(GrvtApiError {
        kind: GrvtErrorKind::Auth,
        code: None,
        http_status: None,
    })
}

fn extract_gravity_cookie(headers: &HeaderMap, now: UtcInstant) -> Option<String> {
    for value in headers.get_all(SET_COOKIE) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        let mut parts = text.split(';').map(str::trim);
        let pair = parts.next().unwrap_or_default();
        let Some((name, token)) = pair.split_once('=') else {
            continue;
        };
        if name.eq_ignore_ascii_case("gravity")
            && !token.trim_matches('"').is_empty()
            && !parts.any(|attribute| clears_cookie(attribute, now))
            && is_clean_text(pair)
        {
            return Some(pair.to_owned());
        }
    }
    None
}

/// `Max-Age <= 0` or an `Expires` that is not after `now` means the cookie is already dead. An
/// unreadable `Expires` cannot prove the cookie is live, so it is refused as well.
fn clears_cookie(attribute: &str, now: UtcInstant) -> bool {
    let Some((name, value)) = attribute.split_once('=') else {
        return false;
    };
    let value = value.trim();
    match name.trim().to_ascii_lowercase().as_str() {
        "max-age" => value.parse::<i64>().is_ok_and(|secs| secs <= 0),
        "expires" => {
            let at = now.utc();
            let time = [at.hour(), at.minute(), at.second()];
            let now_utc = (at.year(), u8::from(at.month()), at.day(), time);
            parse_cookie_date(value).is_none_or(|expires| expires <= now_utc)
        }
        _ => false,
    }
}

/// UTC `(year, month, day, [hour, minute, second])`, which orders chronologically.
type CookieDate = (i32, u8, u8, [u8; 3]);

/// Reads an IMF-fixdate and the older cookie forms (`01-Jan-1970`, two-digit years, asctime).
fn parse_cookie_date(value: &str) -> Option<CookieDate> {
    let (mut day, mut month, mut year, mut time) = (None, None, None, None);
    for token in value.split(|c: char| !c.is_ascii_alphanumeric() && c != ':') {
        if token.contains(':') {
            if time.replace(parse_cookie_time(token)?).is_some() {
                return None;
            }
        } else if token.starts_with(|c: char| c.is_ascii_digit()) {
            if day.is_none() {
                day = Some(token.parse().ok().filter(|d| (1..=31).contains(d))?);
            } else if year.replace(parse_cookie_year(token)?).is_some() {
                return None;
            }
        } else if month.is_none() {
            month = parse_cookie_month(token);
        }
    }
    let (year, month, day) = (year?, month?, day?);
    (day <= days_in_month(year, month)?).then_some((year, month, day, time?))
}

/// Gregorian month length, or `None` for a month outside `1..=12`.
fn days_in_month(year: i32, month: u8) -> Option<u8> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if leap => Some(29),
        2 => Some(28),
        _ => None,
    }
}

fn parse_cookie_time(token: &str) -> Option<[u8; 3]> {
    let mut fields = token.split(':').map(|part| part.parse::<u8>().ok());
    let time = [fields.next()??, fields.next()??, fields.next()??];
    let [hour, minute, second] = time;
    (fields.next().is_none() && hour < 24 && minute < 60 && second < 60).then_some(time)
}

fn parse_cookie_year(token: &str) -> Option<i32> {
    let year = token.parse::<i32>().ok()?;
    match (token.len(), year) {
        (2, 70..=99) => year.checked_add(1900),
        (2, _) => year.checked_add(2000),
        (4, _) => Some(year),
        _ => None,
    }
}

fn parse_cookie_month(token: &str) -> Option<u8> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let name = token.get(..3)?;
    (1_u8..)
        .zip(MONTHS)
        .find_map(|(number, month)| month.eq_ignore_ascii_case(name).then_some(number))
}

impl GrvtHttpError {
    /// `true` when GRVT refused the session cookie, so the next call must log in again.
    pub(crate) fn is_expired_session(&self) -> bool {
        matches!(self, Self::Api(api) if api.is_recoverable_session_401())
    }
}

pub(crate) fn check_status_and_parse_json(
    status: u16,
    headers: &HeaderMap,
    raw: &[u8],
    require_json_on_ok: bool,
) -> Result<Value, GrvtHttpError> {
    let retry_after = headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok());
    if status >= 400 {
        let code = parse_grvt_json_strict(raw)
            .ok()
            .as_ref()
            .and_then(extract_error_code);
        return Err(GrvtHttpError::Api(grvt_classify_error(
            Some(status),
            code,
            retry_after,
        )));
    }
    if !require_json_on_ok && raw.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let parsed = parse_grvt_json_strict(raw)?;
    let obj = parsed
        .as_object()
        .ok_or(GrvtHttpError::InvalidJson("expected_json_object"))?;
    if let Some(code) = extract_nonzero_error_code(obj) {
        if !obj.contains_key("result") {
            return Err(GrvtHttpError::Api(grvt_classify_error(
                Some(status),
                Some(code),
                retry_after,
            )));
        }
    }
    Ok(parsed)
}

fn extract_error_code(value: &Value) -> Option<i64> {
    parse_code_field(value.as_object()?.get("code")?)
}

fn extract_nonzero_error_code(obj: &Map<String, Value>) -> Option<i64> {
    let code = parse_code_field(obj.get("code")?)?;
    (code != 0).then_some(code)
}

fn parse_code_field(raw: &Value) -> Option<i64> {
    match raw {
        Value::Number(num) => num.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Parses JSON bytes strictly, recursively rejecting duplicate object keys and float literals.
pub(crate) fn parse_grvt_json_strict(body: &[u8]) -> Result<Value, GrvtHttpError> {
    let mut duplicate_found = false;
    let mut de = serde_json::Deserializer::from_slice(body);
    let seed = StrictSeed {
        duplicate_found: &mut duplicate_found,
    };
    match seed.deserialize(&mut de) {
        Ok(value) => {
            de.end()
                .map_err(|_| GrvtHttpError::InvalidJson("trailing_bytes"))?;
            Ok(value)
        }
        Err(_) if duplicate_found => Err(GrvtHttpError::InvalidJson("duplicate_json_key")),
        Err(_) => Err(GrvtHttpError::InvalidJson("invalid_json")),
    }
}

struct StrictSeed<'a> {
    duplicate_found: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for StrictSeed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(StrictVisitor {
            duplicate_found: self.duplicate_found,
        })
    }
}

struct StrictVisitor<'a> {
    duplicate_found: &'a mut bool,
}

impl<'de> Visitor<'de> for StrictVisitor<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("strict JSON without duplicate keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictSeed {
            duplicate_found: self.duplicate_found,
        })? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut obj = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if obj.contains_key(&key) {
                *self.duplicate_found = true;
                return Err(serde::de::Error::custom("grvt_duplicate_json_key"));
            }
            let value = map.next_value_seed(StrictSeed {
                duplicate_found: self.duplicate_found,
            })?;
            obj.insert(key, value);
        }
        Ok(Value::Object(obj))
    }
}

/// Returns `true` only when `origin` is `http`/`https` targeting an exact loopback host.
pub(crate) fn is_grvt_loopback_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.trim().split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|p| p > 0) =>
        {
            h
        }
        Some(_) if !authority.ends_with(']') => return false,
        _ => authority,
    };
    host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]")
}
