//! JWT (HS256 / HS512), SHA-512 `query_hash`, HMAC-SHA256 hex signing, percent-encoded
//! `application/x-www-form-urlencoded` encoding, redacted credentials, and UTC/KST ISO-8601 time
//! helpers (pure workspace deps: `hmac`, `sha2`, `base64`, `hex`, `qb-types`).
use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use qb_http_client::header::HeaderValue;
use qb_types::{time::UtcInstant, Secret};
use sha2::{Digest, Sha256, Sha512};

use crate::core::ConnectorError;

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

const KST_OFFSET_MS: i64 = 9 * 3_600 * 1_000;
const MS_PER_DAY: i64 = 86_400 * 1_000;

/// Supported HMAC JWT signing algorithms for Upbit / Bithumb.
///
/// Default is [`Self::Hs256`] to match the reference client verbatim; [`Self::Hs512`] is also
/// supported for Upbit/Bithumb servers accepting HS512 tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JwtAlg {
    #[default]
    Hs256,
    Hs512,
}

impl JwtAlg {
    pub const fn as_header_str(self) -> &'static str {
        match self {
            Self::Hs256 => "HS256",
            Self::Hs512 => "HS512",
        }
    }
}

/// Redacted API key and secret shared across KRW spot adapters.
pub struct KrwCredentials {
    pub api_key: Secret<String>,
    pub api_secret: Secret<String>,
}

impl KrwCredentials {
    pub fn new(api_key: Secret<String>, api_secret: Secret<String>) -> Self {
        Self {
            api_key,
            api_secret,
        }
    }
}

impl fmt::Debug for KrwCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KrwCredentials")
            .field("api_key", &"[REDACTED]")
            .field("api_secret", &"[REDACTED]")
            .finish()
    }
}

pub(crate) fn validate_credentials(
    venue_label: &str,
    creds: &KrwCredentials,
) -> Result<(), ConnectorError> {
    let key = creds.api_key.expose();
    if key.is_empty()
        || key.len() > 256
        || key.trim() != key
        || key.bytes().any(|b| b < 0x20 || b == 0x7f)
        || HeaderValue::from_str(key).is_err()
    {
        return Err(ConnectorError::invalid_config(format!(
            "invalid_{venue_label}_api_key"
        )));
    }
    let secret = creds.api_secret.expose();
    if secret.is_empty() || secret.trim() != secret || secret.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ConnectorError::invalid_config(format!(
            "invalid_{venue_label}_api_secret"
        )));
    }
    Ok(())
}

/// Converts [`UtcInstant`] into unsigned Unix milliseconds.
pub(crate) fn unix_millis(instant: UtcInstant) -> Result<u64, ConnectorError> {
    let nanos = instant.utc().unix_timestamp_nanos();
    if nanos < 0 {
        return Err(ConnectorError::ClockFailure);
    }
    u64::try_from(nanos / 1_000_000).map_err(|_| ConnectorError::ClockFailure)
}

/// Derives a unique UUID-v4-shaped nonce string using `observed_at` and an atomic monotonic counter
/// (no `SystemTime::now()` or external `uuid`/`rand` dependency required).
pub(crate) fn next_nonce(counter: &AtomicU64, observed_at: UtcInstant) -> String {
    static PROCESS_SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let seq = counter.fetch_add(1, Ordering::Relaxed);
    let nanos = observed_at.utc().unix_timestamp_nanos();
    let mut hasher = Sha256::new();
    hasher.update(b"qb-krw-nonce-v1:");
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        PROCESS_SEQUENCE
            .fetch_add(1, Ordering::Relaxed)
            .to_le_bytes(),
    );
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    for (idx, slot) in bytes.iter_mut().enumerate() {
        if let Some(val) = digest.get(idx) {
            *slot = *val;
        }
    }
    if let Some(b6) = bytes.get_mut(6) {
        *b6 = (*b6 & 0x0f) | 0x40;
    }
    if let Some(b8) = bytes.get_mut(8) {
        *b8 = (*b8 & 0x3f) | 0x80;
    }
    let full = hex::encode(bytes);
    let mut out = String::with_capacity(36);
    for (idx, ch) in full.chars().enumerate() {
        if matches!(idx, 8 | 12 | 16 | 20) {
            out.push('-');
        }
        out.push(ch);
    }
    out
}

/// Encodes ordered `(key, value)` pairs identically to Python's `urllib.parse.urlencode`.
///
/// Leaves `A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~` unencoded, maps space to `+`, and percent-encodes
/// all other UTF-8 bytes with uppercase hex (`%3A`, etc.).
pub fn url_encode_params(params: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (key, value)) in params.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        push_form_encoded(&mut out, key);
        out.push('=');
        push_form_encoded(&mut out, value);
    }
    out
}

fn push_form_encoded(out: &mut String, input: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else if byte == b' ' {
            out.push('+');
        } else {
            out.push('%');
            let hi = usize::from(byte >> 4);
            let lo = usize::from(byte & 0x0f);
            if let (Some(&h), Some(&l)) = (HEX.get(hi), HEX.get(lo)) {
                out.push(char::from(h));
                out.push(char::from(l));
            }
        }
    }
}

/// Lowercase hex SHA-512 digest matching Upbit/Bithumb `query_hash`.
pub fn sha512_hex(message: &str) -> String {
    hex::encode(Sha512::digest(message.as_bytes()))
}

/// Lowercase hex HMAC-SHA256 digest matching the reference client.
pub fn hmac_sha256_hex(secret: &str, message: &str) -> Result<String, ConnectorError> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| ConnectorError::invalid_config("krw_hmac_init_failed"))?;
    mac.update(message.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Encodes a compact JWT (`base64url(header).base64url(payload).base64url(sig)`) with HS256 or HS512.
pub fn encode_jwt(alg: JwtAlg, secret: &str, payload_json: &str) -> Result<String, ConnectorError> {
    let header_json = format!(r#"{{"alg":"{}","typ":"JWT"}}"#, alg.as_header_str());
    let header_b64 = URL_SAFE_NO_PAD.encode(header_json.as_bytes());
    let body_b64 = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let signing_input = format!("{header_b64}.{body_b64}");
    let sig_b64 = match alg {
        JwtAlg::Hs256 => {
            let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
                .map_err(|_| ConnectorError::invalid_config("krw_jwt_init_failed"))?;
            mac.update(signing_input.as_bytes());
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        }
        JwtAlg::Hs512 => {
            let mut mac = HmacSha512::new_from_slice(secret.as_bytes())
                .map_err(|_| ConnectorError::invalid_config("krw_jwt_init_failed"))?;
            mac.update(signing_input.as_bytes());
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        }
    };
    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Formats a UTC epoch-millisecond timestamp as `YYYY-MM-DDTHH:MM:SSZ` (Upbit candle `to`).
pub fn format_iso_utc_from_ms(ms: i64) -> Option<String> {
    let (y, m, d, hh, mm, ss) = split_epoch_ms(ms)?;
    Some(format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
}

/// Formats a UTC epoch-millisecond timestamp as naive KST `YYYY-MM-DDTHH:MM:SS` (Bithumb candle `to`).
///
/// Bithumb rejects any timezone suffix (`Z` / `+00:00`) with HTTP 200 error `400`.
pub fn format_naive_kst_from_ms(ms: i64) -> Option<String> {
    let kst_ms = ms.checked_add(KST_OFFSET_MS)?;
    let (y, m, d, hh, mm, ss) = split_epoch_ms(kst_ms)?;
    Some(format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}"))
}

fn split_epoch_ms(ms: i64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let days = ms.div_euclid(MS_PER_DAY);
    let rem_ms = ms.rem_euclid(MS_PER_DAY);
    let secs = rem_ms / 1_000;
    let hh = u32::try_from(secs / 3_600).ok()?;
    let mm = u32::try_from((secs % 3_600) / 60).ok()?;
    let ss = u32::try_from(secs % 60).ok()?;
    let (y, m, d) = civil_from_days(days)?;
    Some((y, m, d, hh, mm, ss))
}

/// Parses ISO-8601 `YYYY-MM-DDTHH:MM:SS[.frac][Z|+HH:MM|-HH:MM]` into UTC epoch milliseconds.
/// Naive strings (like Upbit/Bithumb `candle_date_time_utc`) are interpreted as UTC.
pub fn parse_iso_to_unix_ms(raw: &str) -> Option<i64> {
    let text = raw.trim();
    let (date_part, time_and_tz) = text.split_once('T')?;
    let (year, month, day) = parse_ymd(date_part)?;
    let (time_part, offset_secs) = split_tz_offset(time_and_tz)?;
    let (hms, frac_ms) = match time_part.split_once('.') {
        Some((h, frac)) => (h, parse_frac_millis(frac)?),
        None => (time_part, 0),
    };
    let (hh, mm, ss) = parse_hms(hms)?;
    let days = days_from_civil(year, month, day)?;
    if civil_from_days(days)? != (year, month, day) {
        return None;
    }
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hh) * 3_600 + i64::from(mm) * 60 + i64::from(ss))?
        .checked_sub(offset_secs)?;
    total_secs.checked_mul(1_000)?.checked_add(frac_ms)
}

fn parse_ymd(s: &str) -> Option<(i64, u32, u32)> {
    let mut parts = s.split('-');
    let y = parts.next()?.parse::<i64>().ok()?;
    let m = parts.next()?.parse::<u32>().ok()?;
    let d = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let hh = parts.next()?.parse::<u32>().ok()?;
    let mm = parts.next()?.parse::<u32>().ok()?;
    let ss = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    Some((hh, mm, ss))
}

fn split_tz_offset(s: &str) -> Option<(&str, i64)> {
    if let Some(bare) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Some((bare, 0));
    }
    if let Some((bare, tz)) = s.rsplit_once('+') {
        return Some((bare, parse_offset_hhmm(tz)?));
    }
    if let Some((bare, tz)) = s.rsplit_once('-') {
        return Some((bare, -parse_offset_hhmm(tz)?));
    }
    Some((s, 0))
}

fn parse_offset_hhmm(tz: &str) -> Option<i64> {
    let (hh_s, mm_s) = tz.split_once(':')?;
    let hh = hh_s.parse::<i64>().ok()?;
    let mm = mm_s.parse::<i64>().ok()?;
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
        return None;
    }
    Some(hh * 3_600 + mm * 60)
}

fn parse_frac_millis(frac: &str) -> Option<i64> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digits = [b'0'; 3];
    for (idx, b) in frac.bytes().take(3).enumerate() {
        if let Some(slot) = digits.get_mut(idx) {
            *slot = b;
        }
    }
    let text = std::str::from_utf8(&digits).ok()?;
    text.parse::<i64>().ok()
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let m = i64::from(month);
    let d = i64::from(day);
    let y = if m <= 2 { year.checked_sub(1)? } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?.checked_add(doe - 719_468)
}

fn civil_from_days(z: i64) -> Option<(i64, u32, u32)> {
    let z_shifted = z.checked_add(719_468)?;
    let era = z_shifted.div_euclid(146_097);
    let doe = z_shifted.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let final_y = if m <= 2 { y + 1 } else { y };
    Some((final_y, u32::try_from(m).ok()?, u32::try_from(d).ok()?))
}
