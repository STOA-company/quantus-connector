//! Explicit form-encoded Meritz OAuth2 token issuance (`POST /oauth2/token`, loopback only).
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Secret,
};
use serde_json::Value;

use crate::{
    adapters::meritz::{
        auth::{validate_app_key, validate_app_secret, MeritzCredentials},
        env::{reject_virtual_account, require_loopback_origin, require_mock_env, MeritzEnv},
        errors::{meritz_sanitize_code, MERITZ_SERVER_ERROR_CODE},
        json::parse_json_reject_duplicate_keys,
        parse::encode_query_string,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
};

/// Meritz OAuth2 client-credentials token issuance path (`application/x-www-form-urlencoded`).
pub const MERITZ_OAUTH_TOKEN_PATH: &str = "/oauth2/token";

/// Explicit OAuth2 client-credentials token issuance request (`Mock` loopback only; never `virtual`).
pub struct MeritzTokenIssueRequest {
    pub env: MeritzEnv,
    pub base_url: String,
    pub virtual_account: bool,
    pub app_key: Secret<String>,
    pub app_secret: Secret<String>,
}

impl MeritzTokenIssueRequest {
    pub fn mock(
        base_url: impl Into<String>,
        app_key: Secret<String>,
        app_secret: Secret<String>,
    ) -> Self {
        Self {
            env: MeritzEnv::Mock,
            base_url: base_url.into(),
            virtual_account: false,
            app_key,
            app_secret,
        }
    }

    pub fn with_env(mut self, env: MeritzEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_virtual_account(mut self, virtual_account: bool) -> Self {
        self.virtual_account = virtual_account;
        self
    }
}

impl fmt::Debug for MeritzTokenIssueRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeritzTokenIssueRequest")
            .field("env", &self.env)
            .field("base_url", &self.base_url)
            .field("virtual_account", &self.virtual_account)
            .field("app_key", &"[REDACTED]")
            .field("app_secret", &"[REDACTED]")
            .finish()
    }
}

/// Token tuple returned by explicit `POST /oauth2/token`.
pub struct MeritzIssuedToken {
    pub token: Secret<String>,
    pub token_type: String,
    pub expires_in_secs: i64,
    pub expires_at_unix_secs: i64,
}

impl MeritzIssuedToken {
    pub fn into_credentials(
        self,
        app_key: Secret<String>,
        mac_address: impl Into<String>,
    ) -> MeritzCredentials {
        MeritzCredentials::with_token(app_key, self.token, mac_address)
            .with_token_type(self.token_type)
            .with_expires_at_unix_secs(self.expires_at_unix_secs)
    }
}

impl fmt::Debug for MeritzIssuedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeritzIssuedToken")
            .field("token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .finish()
    }
}

/// Explicitly issues a Meritz Bearer token via form-encoded `POST /oauth2/token`.
///
/// Blocked on `MeritzEnv::Prod`, `virtual_account == true`, and non-loopback origins (0 HTTP).
/// Body-first error classification preserves sanitized error codes without leaking vendor text.
pub async fn issue_meritz_token<C: Clock + ?Sized>(
    request: &MeritzTokenIssueRequest,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzIssuedToken>, ConnectorError> {
    issue_checked(request, clock, deadline, |_| Ok(())).await
}

/// The account enrollment path additionally verifies the replay server's
/// credential-to-account binding before the token can be used.
pub(crate) async fn issue_checked<C: Clock + ?Sized>(
    request: &MeritzTokenIssueRequest,
    clock: &C,
    deadline: Deadline,
    check: impl FnOnce(&qb_http_client::Response) -> Result<(), String>,
) -> Result<Observed<MeritzIssuedToken>, ConnectorError> {
    reject_virtual_account(request.virtual_account)?;
    require_mock_env(request.env)?;
    require_loopback_origin(&request.base_url)?;
    let origin = normalize_origin(&request.base_url, MERITZ_OAUTH_TOKEN_PATH)?;
    require_loopback_origin(&origin)?;
    validate_app_key(request.app_key.expose())?;
    validate_app_secret(request.app_secret.expose())?;

    let form_body = encode_query_string(&[
        ("grant_type", "client_credentials".to_owned()),
        ("client_id", request.app_key.expose().to_owned()),
        ("client_secret", request.app_secret.expose().to_owned()),
        ("scope", "login".to_owned()),
    ]);
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let http =
        NoRetry::new().map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
    let url = format!("{origin}{MERITZ_OAUTH_TOKEN_PATH}");
    let mut response = match http
        .send(
            deadline,
            Method::POST,
            &url,
            headers,
            form_body.into_bytes(),
        )
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: classify_http_error(err),
            });
        }
    };
    let status = response.status();
    let check_err = check(&response).err();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => {
            return Ok(Observed::Unknown {
                reason: check_err.unwrap_or(reason),
            });
        }
    };
    if let Some(reason) = check_err {
        if status == StatusCode::FORBIDDEN {
            if let Some(cred_reason) = classify_meritz_forbidden_token_body(&raw_body) {
                return Ok(Observed::Unknown {
                    reason: cred_reason,
                });
            }
        }
        return Ok(Observed::Unknown { reason });
    }
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(match parse_issued_token_body(&raw_body, now) {
        Observed::Known(_) if status != StatusCode::OK => Observed::Unknown {
            reason: format!("meritz_unexpected_http_status_{}", status.as_u16()),
        },
        parsed @ (Observed::Known(_) | Observed::Unknown { .. }) => parsed,
    })
}

fn parse_issued_token_body(raw_body: &[u8], now: UtcInstant) -> Observed<MeritzIssuedToken> {
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(token_val) = obj.get("access_token") else {
        let code = obj
            .get("rsp_cd")
            .and_then(Value::as_str)
            .and_then(meritz_sanitize_code);
        return match code {
            Some(ref c) if c != MERITZ_SERVER_ERROR_CODE => Observed::Unknown {
                reason: format!("meritz_credentials_rejected_{c}"),
            },
            Some(_) => Observed::Unknown {
                reason: format!("meritz_server_error_{MERITZ_SERVER_ERROR_CODE}"),
            },
            None => Observed::Unknown {
                reason: "meritz_token_response_missing_access_token".to_owned(),
            },
        };
    };
    let Some(token) = token_val.as_str().filter(|s| !s.trim().is_empty()) else {
        return Observed::Unknown {
            reason: "meritz_token_response_invalid_token".to_owned(),
        };
    };
    let token_type = match obj.get("token_type") {
        None => "Bearer",
        Some(v) => match v.as_str().filter(|s| s.eq_ignore_ascii_case("bearer")) {
            Some(tt) => tt,
            None => {
                return Observed::Unknown {
                    reason: "meritz_token_response_invalid_token_type".to_owned(),
                };
            }
        },
    };
    let Some(expires_in) = parse_positive_lifetime(obj.get("expires_in")) else {
        return Observed::Unknown {
            reason: "meritz_token_response_invalid_expires_in".to_owned(),
        };
    };
    let Some(expires_at_unix_secs) = now.utc().unix_timestamp().checked_add(expires_in) else {
        return Observed::Unknown {
            reason: "meritz_token_expiry_overflow".to_owned(),
        };
    };
    Observed::Known(MeritzIssuedToken {
        token: Secret::new(token.to_owned()),
        token_type: token_type.to_owned(),
        expires_in_secs: expires_in,
        expires_at_unix_secs,
    })
}

fn parse_positive_lifetime(raw: Option<&Value>) -> Option<i64> {
    match raw {
        Some(Value::Number(num)) => num.as_i64().filter(|&v| v > 0),
        Some(Value::String(text)) => {
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            text.parse::<i64>().ok().filter(|&v| v > 0)
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

/// Live Meritz `/oauth2/token` returns HTTP 403 with `{"rsp_cd":"EGW00103"}` for invalid `client_id`.
/// Keep generic 403 (or 403 with `access_token`) classified by the caller check so IP blocks stay 409.
fn classify_meritz_forbidden_token_body(raw_body: &[u8]) -> Option<String> {
    let obj = parse_json_reject_duplicate_keys(raw_body).ok()?;
    if obj.contains_key("access_token") {
        return None;
    }
    let code = obj
        .get("rsp_cd")
        .and_then(Value::as_str)
        .and_then(meritz_sanitize_code)?;
    (code == "EGW00103").then(|| format!("meritz_credentials_rejected_{code}"))
}
