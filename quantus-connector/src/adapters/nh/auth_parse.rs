//! NH OAuth2 token response parser (checked expiry bounds) and x-www-form-urlencoded encoder.
use std::time::Duration;

use qb_types::{time::UtcInstant, Observed, Secret};

use crate::adapters::nh::{
    auth::NhIssuedToken,
    json::{parse_json_reject_duplicate_keys, NhJson},
};

/// Upper bound on accepted NH OAuth2 `expires_in` seconds (366 days) preventing arithmetic overflow.
pub(crate) const NH_MAX_TOKEN_EXPIRES_IN_SECS: u64 = 366 * 86_400;
const MAX_SAFE_UNIX_SECS: i64 = 253_402_214_400;

pub(crate) fn parse_issued_token_body(raw_body: &[u8], now: UtcInstant) -> Observed<NhIssuedToken> {
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(token) = obj
        .get("access_token")
        .and_then(NhJson::as_str)
        .filter(|s| !s.chars().any(char::is_control) && !s.trim().is_empty() && s.trim() == *s)
    else {
        return Observed::Unknown {
            reason: "nh_token_response_missing_access_token".to_owned(),
        };
    };
    let token_type = match obj.get("token_type") {
        None => "Bearer",
        Some(NhJson::String(s)) if s.eq_ignore_ascii_case("bearer") => s.as_str(),
        Some(_) => {
            return Observed::Unknown {
                reason: "nh_token_response_invalid_token_type".to_owned(),
            };
        }
    };
    let expires_in = match parse_expires_in_secs(obj.get("expires_in")) {
        Ok(secs) => secs,
        Err(reason) => {
            return Observed::Unknown {
                reason: reason.to_owned(),
            };
        }
    };
    let Some(expires_at) = checked_expiry(now, expires_in) else {
        return Observed::Unknown {
            reason: "nh_token_expiry_overflow".to_owned(),
        };
    };
    Observed::Known(NhIssuedToken {
        access_token: Secret::new(token.to_owned()),
        token_type: token_type.to_owned(),
        expires_in_secs: expires_in,
        expires_at,
    })
}

fn parse_expires_in_secs(raw: Option<&NhJson>) -> Result<u64, &'static str> {
    match raw {
        None => Ok(86_400_u64),
        Some(NhJson::Number(digits)) if digits.bytes().all(|b| b.is_ascii_digit()) => {
            match digits.parse::<u64>() {
                Ok(0) => Err("nh_token_response_invalid_expires_in"),
                Ok(v) if v <= NH_MAX_TOKEN_EXPIRES_IN_SECS => Ok(v),
                Ok(_) | Err(_) => Err("nh_token_expiry_overflow"),
            }
        }
        Some(_) => Err("nh_token_response_invalid_expires_in"),
    }
}

fn checked_expiry(now: UtcInstant, expires_in: u64) -> Option<UtcInstant> {
    let delta = i64::try_from(expires_in).ok()?;
    let target = now.utc().unix_timestamp().checked_add(delta)?;
    if target > MAX_SAFE_UNIX_SECS {
        return None;
    }
    UtcInstant::from_offset(now.utc() + Duration::from_secs(expires_in)).ok()
}

pub(crate) fn form_encode(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            if let Some(&hi) = HEX.get(usize::from(byte >> 4)) {
                out.push(char::from(hi));
            }
            if let Some(&lo) = HEX.get(usize::from(byte & 0x0f)) {
                out.push(char::from(lo));
            }
        }
    }
    out
}

/// Classifies a non-200 NH `/oauth2/token` HTTP response using exact live error codes.
///
/// - `HTTP 403` + `{"error_code":"IGW40031"}` (without `access_token`) => invalid AppKey (`nh_token_invalid_app_key`)
/// - `HTTP 403` + `{"error_code":"IGW40058"}` (without `access_token`) => mock origin cannot issue tokens (`nh_token_mock_origin_forbidden`)
/// - All other statuses/bodies keep `nh_token_http_status_<code>` so genuine IP blocks remain `403`.
pub(crate) fn classify_non_ok_token_body(status_code: u16, raw_body: &[u8]) -> String {
    if status_code == 403 {
        if let Ok(obj) = parse_json_reject_duplicate_keys(raw_body) {
            if !obj.contains_key("access_token") {
                match obj.get("error_code").and_then(NhJson::as_str) {
                    Some("IGW40031") => return "nh_token_invalid_app_key".to_owned(),
                    Some("IGW40058") => return "nh_token_mock_origin_forbidden".to_owned(),
                    _ => {}
                }
            }
        }
    }
    format!("nh_token_http_status_{status_code}")
}

#[cfg(test)]
mod tests {
    use qb_types::{time::UtcInstant, Observed};
    use time::OffsetDateTime;

    use super::{
        classify_non_ok_token_body, parse_issued_token_body, MAX_SAFE_UNIX_SECS,
        NH_MAX_TOKEN_EXPIRES_IN_SECS,
    };

    #[test]
    fn excessive_expires_in_returns_unknown_without_panic() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_769_600)?)?;
        let huge = format!(r#"{{"access_token":"tok","expires_in":{}}}"#, u64::MAX);
        assert!(matches!(
            parse_issued_token_body(huge.as_bytes(), now),
            Observed::Unknown { ref reason } if reason == "nh_token_expiry_overflow"
        ));
        let over_cap = format!(
            r#"{{"access_token":"tok","expires_in":{}}}"#,
            NH_MAX_TOKEN_EXPIRES_IN_SECS + 1
        );
        assert!(matches!(
            parse_issued_token_body(over_cap.as_bytes(), now),
            Observed::Unknown { ref reason } if reason == "nh_token_expiry_overflow"
        ));
        let near_max = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(
            MAX_SAFE_UNIX_SECS - 10,
        )?)?;
        let body = br#"{"access_token":"tok","expires_in":3600}"#;
        assert!(matches!(
            parse_issued_token_body(body, near_max),
            Observed::Unknown { ref reason } if reason == "nh_token_expiry_overflow"
        ));
        Ok(())
    }

    #[test]
    fn classify_non_ok_token_body_maps_live_403_codes_and_preserves_ip_403() {
        assert_eq!(
            classify_non_ok_token_body(403, br#"{"error_code":"IGW40031"}"#),
            "nh_token_invalid_app_key"
        );
        assert_eq!(
            classify_non_ok_token_body(403, br#"{"error_code":"IGW40058"}"#),
            "nh_token_mock_origin_forbidden"
        );
        assert_eq!(
            classify_non_ok_token_body(403, br#"{"error_code":"IP_BLOCK"}"#),
            "nh_token_http_status_403"
        );
        assert_eq!(
            classify_non_ok_token_body(403, br#"{"error_code":"IGW40031","access_token":"x"}"#),
            "nh_token_http_status_403"
        );
        assert_eq!(
            classify_non_ok_token_body(401, br#"{"error_code":"IGW40031"}"#),
            "nh_token_http_status_401"
        );
    }
}
