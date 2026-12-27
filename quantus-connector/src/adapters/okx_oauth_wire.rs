//! OKX OAuth wire serialization, state validation, and token/revocation response parsing.
use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Deadline, UtcInstant},
    Secret,
};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        okx_auth::OkxOAuthCredentials,
        okx_oauth::{
            OAuthConnectionMeta, OAuthConnectionRecord, OAuthConnectionState, OAuthHealthSummary,
            OAuthStateBinding, OAuthTokenPair, OkxOAuthError, OkxOAuthStorePort,
            StateConsumeDecision, OKX_OAUTH_ACCESS_TTL_SECS, OKX_OAUTH_REFRESH_TTL_SECS,
        },
        okx_parse::sanitize_okx_code,
    },
    core::{classify_http_error, is_clean_text, read_body_bounded, Mode, MAX_RESPONSE_BYTES},
};

#[derive(Serialize)]
pub(crate) struct AuthCodeExchangeBody<'a> {
    pub(crate) grant_type: &'static str,
    pub(crate) code: &'a str,
    pub(crate) client_id: &'a str,
    pub(crate) client_secret: &'a str,
    pub(crate) redirect_uri: &'a str,
}

#[derive(Serialize)]
pub(crate) struct RefreshTokenBody<'a> {
    pub(crate) grant_type: &'static str,
    pub(crate) refresh_token: &'a str,
    pub(crate) client_id: &'a str,
    pub(crate) client_secret: &'a str,
}

pub(crate) enum TokenHttpResult {
    Parsed(OAuthTokenPair),
    Revoked { reason: String },
    Ambiguous { reason: String },
}

pub(crate) async fn post_oauth_token_request(
    http: &NoRetry,
    origin: &str,
    token_path: &str,
    body: Vec<u8>,
    now: UtcInstant,
    deadline: Deadline,
) -> TokenHttpResult {
    if !NoRetry::preserves_target(origin, token_path) {
        return TokenHttpResult::Ambiguous {
            reason: "invalid_oauth_token_target".to_owned(),
        };
    }
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let url = format!("{origin}{token_path}");
    let mut response = match http.send(deadline, Method::POST, &url, headers, body).await {
        Ok(resp) => resp,
        Err(error) => {
            return TokenHttpResult::Ambiguous {
                reason: classify_http_error(error),
            };
        }
    };
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return TokenHttpResult::Ambiguous { reason },
    };
    parse_token_response(status, &raw_body, now.utc().unix_timestamp())
}

pub(crate) fn validate_exchange_inputs(
    connection_id: &str,
    binding: &OAuthStateBinding,
    auth_code: &str,
) -> Result<(), OkxOAuthError> {
    if binding.environment == Mode::Live {
        return Err(OkxOAuthError::StateRejected {
            reason: "live_mode_forbidden".to_owned(),
        });
    }
    if !is_clean_text(connection_id) {
        return Err(OkxOAuthError::StateRejected {
            reason: "invalid_connection_id".to_owned(),
        });
    }
    if !is_clean_text(&binding.state) {
        return Err(OkxOAuthError::StateRejected {
            reason: "invalid_oauth_state".to_owned(),
        });
    }
    if !is_clean_text(&binding.user_id) || !is_clean_text(&binding.session_id) {
        return Err(OkxOAuthError::StateRejected {
            reason: "invalid_oauth_state_binding".to_owned(),
        });
    }
    if !is_clean_text(auth_code) {
        return Err(OkxOAuthError::StateRejected {
            reason: "invalid_oauth_auth_code".to_owned(),
        });
    }
    Ok(())
}

pub(crate) async fn consume_state_strict<S: OkxOAuthStorePort + ?Sized>(
    store: &S,
    binding: &OAuthStateBinding,
    now: UtcInstant,
) -> Result<(), OkxOAuthError> {
    match store
        .consume_state(binding, now)
        .await
        .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })?
    {
        StateConsumeDecision::Consumed => Ok(()),
        StateConsumeDecision::NotFound => Err(OkxOAuthError::StateRejected {
            reason: "oauth_state_not_found".to_owned(),
        }),
        StateConsumeDecision::AlreadyConsumed => Err(OkxOAuthError::StateRejected {
            reason: "oauth_state_replayed".to_owned(),
        }),
        StateConsumeDecision::BindingMismatch { reason } => {
            Err(OkxOAuthError::StateRejected { reason })
        }
        StateConsumeDecision::Expired => Err(OkxOAuthError::StateRejected {
            reason: "oauth_state_expired".to_owned(),
        }),
    }
}

pub(crate) async fn expire_refresh<S: OkxOAuthStorePort + ?Sized>(
    store: &S,
    connection_id: &str,
    generation: u64,
    now: UtcInstant,
    as_order_block: bool,
) -> OkxOAuthError {
    let reason = "refresh_token_expired";
    if let Err(mark_err) = store
        .mark_reconsent_required(connection_id, None, generation, reason, now)
        .await
    {
        return OkxOAuthError::StoreUnavailable {
            reason: format!("{reason};lock_persist_failed:{}", mark_err.reason),
        };
    }
    if as_order_block {
        OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::ReconsentRequired {
                reason: reason.to_owned(),
            },
            reason: reason.to_owned(),
        }
    } else {
        OkxOAuthError::ReconsentRequired {
            reason: reason.to_owned(),
        }
    }
}

pub(crate) async fn load_active_non_live<S: OkxOAuthStorePort + ?Sized>(
    store: &S,
    connection_id: &str,
) -> Result<OAuthConnectionRecord, OkxOAuthError> {
    let record = load_or_not_found(store, connection_id).await?;
    if record.environment == Mode::Live {
        return Err(OkxOAuthError::OrdersBlocked {
            state: record.state,
            reason: "live_mode_forbidden".to_owned(),
        });
    }
    check_active_state(&record.state)?;
    Ok(record)
}

pub(crate) async fn load_or_not_found<S: OkxOAuthStorePort + ?Sized>(
    store: &S,
    connection_id: &str,
) -> Result<OAuthConnectionRecord, OkxOAuthError> {
    store
        .load_connection(connection_id)
        .await
        .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })?
        .ok_or(OkxOAuthError::ConnectionNotFound)
}

pub(crate) fn check_active_state(state: &OAuthConnectionState) -> Result<(), OkxOAuthError> {
    match state {
        OAuthConnectionState::Active => Ok(()),
        OAuthConnectionState::RefreshInProgress => Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::RefreshInProgress,
            reason: "oauth_refresh_in_progress".to_owned(),
        }),
        OAuthConnectionState::RotationUnknown { reason }
        | OAuthConnectionState::ReconsentRequired { reason }
        | OAuthConnectionState::Disconnected { reason } => Err(OkxOAuthError::OrdersBlocked {
            state: state.clone(),
            reason: reason.clone(),
        }),
    }
}

pub(crate) fn state_block_reason(state: &OAuthConnectionState) -> String {
    match state {
        OAuthConnectionState::Active => "oauth_state_not_eligible".to_owned(),
        OAuthConnectionState::RefreshInProgress => "oauth_refresh_in_progress".to_owned(),
        OAuthConnectionState::RotationUnknown { reason }
        | OAuthConnectionState::ReconsentRequired { reason }
        | OAuthConnectionState::Disconnected { reason } => reason.clone(),
    }
}

pub(crate) fn clone_oauth_credentials(token: &Secret<String>) -> OkxOAuthCredentials {
    OkxOAuthCredentials::new(Secret::new(token.expose().clone()))
}

pub(crate) fn parse_token_response(
    status: StatusCode,
    raw_body: &[u8],
    now_secs: i64,
) -> TokenHttpResult {
    let payload = serde_json::from_slice::<Value>(raw_body).ok();
    if let Some(revoked) = detect_revocation_error(status, payload.as_ref()) {
        return TokenHttpResult::Revoked { reason: revoked };
    }
    if status != StatusCode::OK {
        return TokenHttpResult::Ambiguous {
            reason: format!("oauth_http_status_{}", status.as_u16()),
        };
    }
    let Some(obj) = payload.as_ref().and_then(Value::as_object) else {
        return TokenHttpResult::Ambiguous {
            reason: "oauth_invalid_json".to_owned(),
        };
    };
    match extract_validated_pair(obj, now_secs) {
        Ok(pair) => TokenHttpResult::Parsed(pair),
        Err(reason) => TokenHttpResult::Ambiguous { reason },
    }
}

fn extract_validated_pair(
    obj: &Map<String, Value>,
    now_secs: i64,
) -> Result<OAuthTokenPair, String> {
    let access = extract_clean_token(obj, "access_token", "oauth_missing_access_token")?;
    let refresh = extract_clean_token(obj, "refresh_token", "oauth_missing_refresh_token")?;
    let scope = obj
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !is_valid_trade_scope(&scope) {
        return Err("oauth_invalid_scope".to_owned());
    }
    let expires_in = parse_ttl_secs(obj.get("expires_in"), OKX_OAUTH_ACCESS_TTL_SECS, false)
        .ok_or_else(|| "oauth_invalid_access_ttl".to_owned())?;
    let refresh_expires_in = parse_ttl_secs(
        obj.get("refresh_expires_in"),
        OKX_OAUTH_REFRESH_TTL_SECS,
        true,
    )
    .ok_or_else(|| "oauth_invalid_refresh_ttl".to_owned())?;
    let access_expires_at_unix_secs = now_secs
        .checked_add(expires_in)
        .ok_or_else(|| "oauth_access_expiry_overflow".to_owned())?;
    let refresh_expires_at_unix_secs = now_secs
        .checked_add(refresh_expires_in)
        .ok_or_else(|| "oauth_refresh_expiry_overflow".to_owned())?;
    Ok(OAuthTokenPair {
        access_token: Secret::new(access),
        refresh_token: Secret::new(refresh),
        scope,
        access_expires_at_unix_secs,
        refresh_expires_at_unix_secs,
    })
}

fn extract_clean_token(
    obj: &Map<String, Value>,
    field: &str,
    err_reason: &str,
) -> Result<String, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && !t.bytes().any(|b| b <= 0x20 || b >= 0x7f))
        .map(str::to_owned)
        .ok_or_else(|| err_reason.to_owned())
}

fn detect_revocation_error(status: StatusCode, payload: Option<&Value>) -> Option<String> {
    if let Some(obj) = payload.and_then(Value::as_object) {
        if let Some(error) = obj.get("error").and_then(Value::as_str) {
            if matches!(
                error,
                "invalid_grant" | "access_denied" | "unauthorized_client" | "token_revoked"
            ) {
                return Some(format!("oauth_revoked_{}", sanitize_okx_code(error)));
            }
        }
        if let Some(code) = obj.get("code").and_then(Value::as_str) {
            if matches!(code, "50111" | "50113" | "50119" | "50120") {
                return Some(format!("oauth_revoked_code_{}", sanitize_okx_code(code)));
            }
        }
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Some(format!("oauth_revoked_http_{}", status.as_u16()));
    }
    None
}

fn is_valid_trade_scope(scope: &str) -> bool {
    let mut has_trade = false;
    for token in scope.split(|ch: char| ch.is_ascii_whitespace() || ch == ',') {
        if token.is_empty() {
            continue;
        }
        if token.eq_ignore_ascii_case("withdraw") || token.eq_ignore_ascii_case("withdrawal") {
            return false;
        }
        if token.eq_ignore_ascii_case("trade") || token.eq_ignore_ascii_case("fast_api") {
            has_trade = true;
        }
    }
    has_trade
}

fn parse_ttl_secs(raw: Option<&Value>, max_secs: i64, allow_default: bool) -> Option<i64> {
    let value = match raw {
        None | Some(Value::Null) if allow_default => return Some(max_secs),
        Some(Value::Number(num)) => num.as_i64()?,
        Some(Value::String(text)) => text.parse::<i64>().ok()?,
        _ => return None,
    };
    if value <= 0 || value > max_secs {
        return None;
    }
    Some(value)
}

pub(crate) fn aggregate_health(
    rows: &[OAuthConnectionMeta],
    heartbeat: Option<UtcInstant>,
    now_secs: i64,
    refresh_lead_secs: i64,
    heartbeat_max_age_secs: i64,
) -> OAuthHealthSummary {
    let mut expiring_soon_count = 0usize;
    let mut consecutive_failures = 0u32;
    let mut reconsent_required_count = 0usize;
    let mut rotation_unknown_count = 0usize;
    let mut last_success_at: Option<UtcInstant> = None;

    for row in rows {
        consecutive_failures = consecutive_failures.max(row.consecutive_failures);
        if let Some(ts) = row.last_success_at {
            let replace = last_success_at.is_none_or(|prev| {
                ts.utc().unix_timestamp_nanos() > prev.utc().unix_timestamp_nanos()
            });
            if replace {
                last_success_at = Some(ts);
            }
        }
        match &row.state {
            OAuthConnectionState::Active | OAuthConnectionState::RefreshInProgress => {
                if now_secs >= row.refresh_expires_at_unix_secs {
                    reconsent_required_count += 1;
                } else if now_secs
                    >= row
                        .access_expires_at_unix_secs
                        .saturating_sub(refresh_lead_secs)
                {
                    expiring_soon_count += 1;
                }
            }
            OAuthConnectionState::ReconsentRequired { .. } => reconsent_required_count += 1,
            OAuthConnectionState::RotationUnknown { .. } => rotation_unknown_count += 1,
            OAuthConnectionState::Disconnected { .. } => {}
        }
    }

    let worker_heartbeat_stale = match heartbeat {
        None => true,
        Some(hb) => {
            let hb_secs = hb.utc().unix_timestamp();
            now_secs < hb_secs || now_secs.saturating_sub(hb_secs) > heartbeat_max_age_secs
        }
    };

    OAuthHealthSummary {
        expiring_soon_count,
        consecutive_failures,
        reconsent_required_count,
        rotation_unknown_count,
        last_success_at,
        worker_heartbeat_stale,
    }
}
