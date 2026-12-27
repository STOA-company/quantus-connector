//! Saxo OAuth 2.0 rotating refresh-token state machine.
use std::sync::Mutex;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use qb_http_client::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry,
};
use qb_types::{
    time::{Clock, Deadline},
    Secret,
};
use serde_json::Value;

use crate::{
    adapters::{
        digitalx::{
            auth::{encode_form_params, is_valid_secret_value},
            json::parse_strict_json,
        },
        saxo::types::{SaxoCredentials, SaxoTokenState},
    },
    core::{read_body_bounded, ConnectorError, MAX_RESPONSE_BYTES},
};

const REFRESH_MARGIN_SECS: i64 = 60;

pub(crate) struct SaxoAuthState {
    account_key: Secret<String>,
    app_key: Secret<String>,
    app_secret: Option<Secret<String>>,
    redirect_uri: Option<String>,
    token_origin: String,
    token_path: String,
    current: Mutex<SaxoTokenState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshFailure {
    Refused,
    Transport,
}

impl SaxoAuthState {
    pub(crate) fn new(
        creds: SaxoCredentials,
        token_origin: String,
        token_path: String,
    ) -> Result<Self, ConnectorError> {
        if !is_valid_secret_value(creds.account_key.expose())
            || !is_valid_secret_value(creds.app_key.expose())
            || !is_valid_secret_value(creds.access_token.expose())
        {
            return Err(ConnectorError::invalid_config("saxo_invalid_credentials"));
        }
        if let Some(ref secret) = creds.app_secret {
            if !is_valid_secret_value(secret.expose()) {
                return Err(ConnectorError::invalid_config("saxo_invalid_app_secret"));
            }
        }
        let state = SaxoTokenState {
            access_token: creds.access_token,
            expires_at_unix_secs: creds.expires_at_unix_secs,
            refresh_token: creds.refresh_token,
        };
        Ok(Self {
            account_key: creds.account_key,
            app_key: creds.app_key,
            app_secret: creds.app_secret,
            redirect_uri: creds.redirect_uri,
            token_origin,
            token_path,
            current: Mutex::new(state),
        })
    }

    pub(crate) fn account_key(&self) -> &str {
        self.account_key.expose()
    }

    pub(crate) fn bearer_header(&self) -> Result<HeaderValue, ConnectorError> {
        let guard = self
            .current
            .lock()
            .map_err(|_| ConnectorError::invalid_config("saxo_token_lock_poisoned"))?;
        HeaderValue::from_str(&format!("Bearer {}", guard.access_token.expose()))
            .map_err(|_| ConnectorError::invalid_config("saxo_invalid_bearer_header"))
    }

    pub(crate) fn snapshot(&self) -> Option<SaxoTokenState> {
        self.current.lock().ok().map(|g| g.clone())
    }

    pub(crate) fn is_expired_locally<C: Clock + ?Sized>(&self, clock: &C) -> bool {
        let Ok(now) = clock.now() else {
            return false;
        };
        let Ok(guard) = self.current.lock() else {
            return false;
        };
        let Some(exp) = guard.expires_at_unix_secs else {
            return false;
        };
        now.utc().unix_timestamp() >= exp.saturating_sub(REFRESH_MARGIN_SECS)
    }

    /// Executes OAuth rotating refresh once, retrying at most once if `reload_stored_refresh`
    /// supplies a DIFFERENT stored refresh token (concurrent rotation by another process).
    pub(crate) async fn refresh<C, R>(
        &self,
        http: &NoRetry,
        clock: &C,
        deadline: Deadline,
        mut reload_stored_refresh: R,
    ) -> Result<SaxoTokenState, RefreshFailure>
    where
        C: Clock + ?Sized,
        R: FnMut() -> Option<String>,
    {
        let Some(app_secret) = self.app_secret.as_ref() else {
            return Err(RefreshFailure::Refused);
        };
        let mut refresh_token = {
            let guard = self.current.lock().map_err(|_| RefreshFailure::Refused)?;
            guard
                .refresh_token
                .as_ref()
                .map(|s| s.expose().clone())
                .filter(|s| !s.is_empty())
                .ok_or(RefreshFailure::Refused)?
        };
        let basic_raw = format!("{}:{}", self.app_key.expose(), app_secret.expose());
        let basic_val = format!("Basic {}", BASE64_STANDARD.encode(basic_raw.as_bytes()));
        let auth_hdr = HeaderValue::from_str(&basic_val).map_err(|_| RefreshFailure::Refused)?;

        let mut token_body = None;
        for attempt in 0u8..2u8 {
            let reply = self
                .send_refresh_once(http, &auth_hdr, &refresh_token, deadline)
                .await?;
            if let Some(map) = reply {
                token_body = Some(map);
                break;
            }
            if attempt == 0 {
                if let Some(stored) = reload_stored_refresh().filter(|s| !s.is_empty()) {
                    if stored != refresh_token {
                        refresh_token = stored;
                        continue;
                    }
                }
            }
            return Err(RefreshFailure::Refused);
        }
        let body = token_body.ok_or(RefreshFailure::Refused)?;
        self.apply_refresh_body(&body, refresh_token, clock)
    }

    async fn send_refresh_once(
        &self,
        http: &NoRetry,
        auth_hdr: &HeaderValue,
        refresh_token: &str,
        deadline: Deadline,
    ) -> Result<Option<serde_json::Map<String, Value>>, RefreshFailure> {
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        if let Some(ref uri) = self.redirect_uri {
            form.push(("redirect_uri", uri.as_str()));
        }
        let encoded = encode_form_params(&form);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth_hdr.clone());
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        let url = format!("{}{}", self.token_origin, self.token_path);
        let mut resp = http
            .send(deadline, Method::POST, &url, headers, encoded.into_bytes())
            .await
            .map_err(|_| RefreshFailure::Transport)?;
        let status = resp.status().as_u16();
        let bytes = read_body_bounded(&mut resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|_| RefreshFailure::Transport)?;
        if status == 200 {
            if let Ok(Value::Object(map)) = parse_strict_json(&bytes) {
                if map
                    .get("access_token")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty())
                {
                    return Ok(Some(map));
                }
            }
        }
        Ok(None)
    }

    fn apply_refresh_body<C: Clock + ?Sized>(
        &self,
        body: &serde_json::Map<String, Value>,
        previous_refresh: String,
        clock: &C,
    ) -> Result<SaxoTokenState, RefreshFailure> {
        let new_access = body
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or(RefreshFailure::Refused)?
            .to_owned();
        if !is_valid_secret_value(&new_access) {
            return Err(RefreshFailure::Refused);
        }
        let expires_at = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .and_then(|s| {
                clock
                    .now()
                    .ok()
                    .map(|n| n.utc().unix_timestamp().saturating_add(s))
            });
        let next_refresh = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(previous_refresh);
        let updated = SaxoTokenState {
            access_token: Secret::new(new_access),
            expires_at_unix_secs: expires_at,
            refresh_token: Some(Secret::new(next_refresh)),
        };
        let mut guard = self.current.lock().map_err(|_| RefreshFailure::Refused)?;
        *guard = updated.clone();
        Ok(updated)
    }
}
