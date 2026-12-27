//! KIS mock access-token issuance (`POST /oauth2/tokenP`) for read-only paper accounts.
//!
//! Only two kinds of origin are ever contacted: the loopback/mock allowlist (tests, replay) and —
//! when the caller explicitly opts in through the dev official demo host policy — the pinned
//! official KIS mock origin. The production host (`openapi.koreainvestment.com:9443`) is refused
//! before any I/O. The issued token never appears in `Debug`, errors or logs.
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{time::Deadline, Secret};
use serde_json::Value;

use crate::{
    adapters::kis::env::require_allowed_kis_read_origin,
    core::{normalize_origin, read_body_bounded},
};

const TOKEN_PATH: &str = "/oauth2/tokenP";
const MAX_TOKEN_REPLY_BYTES: usize = 16 * 1024;
/// KIS mock tokens last about a day; anything shorter than this is treated as unusable.
const MIN_LIFETIME_SECS: u64 = 120;
/// Never cache longer than a day even if the broker says otherwise.
const MAX_LIFETIME_SECS: u64 = 86_400;

/// Why a token could not be issued. Carries no broker text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisMockTokenError {
    /// Origin outside the loopback/mock allowlist and the opted-in official mock pin.
    ForbiddenOrigin,
    /// The broker rejected the app key/secret (4xx).
    Credentials,
    /// Transport failure, 5xx, rate limit or an unreadable reply.
    Unavailable,
}

/// A freshly issued bearer and how many seconds it is usable for.
pub struct KisMockToken {
    pub access_token: Secret<String>,
    pub expires_in_secs: u64,
}

impl fmt::Debug for KisMockToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KisMockToken")
            .field("access_token", &"<redacted>")
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

/// Issues a KIS mock access token for `app_key`/`app_secret`.
///
/// `allow_official_mock` must come from `DevOfficialDemoHostPolicy::apply_kis_read_only`
/// (dev only); without it only loopback/mock origins are accepted.
pub async fn issue_kis_mock_token(
    origin: &str,
    allow_official_mock: bool,
    app_key: &Secret<String>,
    app_secret: &Secret<String>,
    deadline: Deadline,
) -> Result<KisMockToken, KisMockTokenError> {
    let origin =
        normalize_origin(origin, TOKEN_PATH).map_err(|_| KisMockTokenError::ForbiddenOrigin)?;
    require_allowed_kis_read_origin(&origin, allow_official_mock)
        .map_err(|_| KisMockTokenError::ForbiddenOrigin)?;
    let clean = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
    if !clean(app_key.expose()) || !clean(app_secret.expose()) {
        return Err(KisMockTokenError::Credentials);
    }
    let body = serde_json::to_vec(&serde_json::json!({
        "grant_type": "client_credentials",
        "appkey": app_key.expose(),
        "appsecret": app_secret.expose(),
    }))
    .map_err(|_| KisMockTokenError::Unavailable)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    let http = NoRetry::new().map_err(|_| KisMockTokenError::Unavailable)?;
    let url = format!("{origin}{TOKEN_PATH}");
    let mut response = http
        .send(deadline, Method::POST, &url, headers, body)
        .await
        .map_err(|_| KisMockTokenError::Unavailable)?;
    let status = response.status();
    let bytes = read_body_bounded(&mut response, MAX_TOKEN_REPLY_BYTES)
        .await
        .map_err(|_| KisMockTokenError::Unavailable)?;
    parse_token_reply(status, &bytes)
}

fn parse_token_reply(status: StatusCode, bytes: &[u8]) -> Result<KisMockToken, KisMockTokenError> {
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(KisMockTokenError::Unavailable);
    }
    if status.is_client_error() {
        return Err(KisMockTokenError::Credentials);
    }
    if status != StatusCode::OK {
        return Err(KisMockTokenError::Unavailable);
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|_| KisMockTokenError::Unavailable)?;
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.len() <= 4096 && t.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(KisMockTokenError::Unavailable)?;
    if value
        .get("token_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
    {
        return Err(KisMockTokenError::Unavailable);
    }
    let expires_in = value
        .get("expires_in")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|secs| *secs >= MIN_LIFETIME_SECS)
        .ok_or(KisMockTokenError::Unavailable)?;
    Ok(KisMockToken {
        access_token: Secret::new(token.to_owned()),
        expires_in_secs: expires_in.min(MAX_LIFETIME_SECS),
    })
}

#[cfg(test)]
mod tests {
    use super::{issue_kis_mock_token, parse_token_reply, KisMockTokenError};
    use qb_http_client::StatusCode;
    use qb_types::{time::Deadline, Secret};
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn secret(s: &str) -> Secret<String> {
        Secret::new(s.to_owned())
    }

    fn attempt(
        origin: &str,
        opted_in: bool,
    ) -> Result<Option<KisMockTokenError>, Box<dyn std::error::Error>> {
        let deadline = Deadline::after(Duration::from_millis(50)).ok_or("deadline")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(runtime
            .block_on(issue_kis_mock_token(
                origin,
                opted_in,
                &secret("PSappkey0001"),
                &secret("appsecret0001"),
                deadline,
            ))
            .err())
    }

    #[test]
    fn production_host_is_refused_before_any_io_even_when_opted_in() -> TestResult {
        for origin in [
            "https://openapi.koreainvestment.com:9443",
            "http://openapivts.koreainvestment.com:29443",
            "https://openapivts.koreainvestment.com",
            "https://evil.example.com",
        ] {
            for opted_in in [false, true] {
                assert_eq!(
                    attempt(origin, opted_in)?,
                    Some(KisMockTokenError::ForbiddenOrigin),
                    "{origin}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn official_mock_host_needs_the_explicit_opt_in() -> TestResult {
        assert_eq!(
            attempt("https://openapivts.koreainvestment.com:29443", false)?,
            Some(KisMockTokenError::ForbiddenOrigin)
        );
        Ok(())
    }

    #[test]
    fn reply_parsing_is_strict_and_redacted() -> TestResult {
        let ok = br#"{"access_token":"tok-abc","token_type":"Bearer","expires_in":86400}"#;
        let token = parse_token_reply(StatusCode::OK, ok).map_err(|_| "token")?;
        assert_eq!(token.expires_in_secs, 86_400);
        assert!(!format!("{token:?}").contains("tok-abc"));
        let cases: [(StatusCode, &[u8], KisMockTokenError); 6] = [
            (StatusCode::FORBIDDEN, b"{}", KisMockTokenError::Credentials),
            (
                StatusCode::TOO_MANY_REQUESTS,
                b"{}",
                KisMockTokenError::Unavailable,
            ),
            (
                StatusCode::BAD_GATEWAY,
                b"{}",
                KisMockTokenError::Unavailable,
            ),
            (StatusCode::OK, b"not json", KisMockTokenError::Unavailable),
            (
                StatusCode::OK,
                br#"{"access_token":"t","expires_in":30}"#,
                KisMockTokenError::Unavailable,
            ),
            (
                StatusCode::OK,
                br#"{"access_token":"t","token_type":"mac","expires_in":86400}"#,
                KisMockTokenError::Unavailable,
            ),
        ];
        for (status, body, want) in cases {
            assert_eq!(parse_token_reply(status, body).err(), Some(want));
        }
        Ok(())
    }
}
