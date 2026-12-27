//! OKX OAuth broker lifecycle manager: code exchange, single-refresher rotation, and health metrics.
mod rotation;

use std::fmt;

use qb_http_client::NoRetry;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Secret,
};

use crate::{
    adapters::{
        okx_auth::OkxOAuthCredentials,
        okx_oauth::{
            OAuthAccessDecision, OAuthConnectionRecord, OAuthConnectionState, OAuthHealthSummary,
            OAuthStateBinding, OkxOAuthConfig, OkxOAuthError, OkxOAuthStorePort,
        },
        okx_oauth_client::rotation::{rotate_with_lease, RotationEndpoint},
        okx_oauth_wire::{
            aggregate_health, check_active_state, clone_oauth_credentials, consume_state_strict,
            expire_refresh, load_active_non_live, load_or_not_found, post_oauth_token_request,
            validate_exchange_inputs, AuthCodeExchangeBody, TokenHttpResult,
        },
    },
    core::{is_clean_text, Mode},
    mock_origin::normalize_mock_origin,
};

/// OKX OAuth broker lifecycle manager backed by a pure [`OkxOAuthStorePort`] and [`NoRetry`].
pub struct OkxOAuthManager {
    origin: String,
    token_path: String,
    client_id: String,
    client_secret: Secret<String>,
    redirect_uri: String,
    refresh_lead_secs: i64,
    worker_heartbeat_max_age_secs: i64,
    http: NoRetry,
}

impl fmt::Debug for OkxOAuthManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OkxOAuthManager")
            .field("origin", &self.origin)
            .field("token_path", &self.token_path)
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret)
            .field("refresh_lead_secs", &self.refresh_lead_secs)
            .finish()
    }
}

impl OkxOAuthManager {
    /// Builds an OAuth manager with a loopback or mock token endpoint and validated TTLs.
    pub fn new(config: OkxOAuthConfig) -> Result<Self, OkxOAuthError> {
        config.validate()?;
        let origin =
            normalize_mock_origin(&config.token_base_url, &config.token_path).map_err(|_| {
                OkxOAuthError::InvalidConfig {
                    reason: "invalid_oauth_token_base_url".to_owned(),
                }
            })?;
        let http = NoRetry::new().map_err(|_| OkxOAuthError::InvalidConfig {
            reason: "http_client_init_failed".to_owned(),
        })?;
        Ok(Self {
            origin,
            token_path: config.token_path,
            client_id: config.client_id,
            client_secret: config.client_secret,
            redirect_uri: config.redirect_uri,
            refresh_lead_secs: config.refresh_lead_secs,
            worker_heartbeat_max_age_secs: config.worker_heartbeat_max_age_secs,
            http,
        })
    }

    /// Consumes a one-time bound `state` and exchanges an authorization code over 1 `NoRetry` POST.
    pub async fn exchange_code<S, C>(
        &self,
        connection_id: &str,
        binding: &OAuthStateBinding,
        auth_code: &str,
        store: &S,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OAuthConnectionRecord, OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_exchange_inputs(connection_id, binding, auth_code)?;
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        consume_state_strict(store, binding, now).await?;
        let body = serde_json::to_vec(&AuthCodeExchangeBody {
            grant_type: "authorization_code",
            code: auth_code,
            client_id: &self.client_id,
            client_secret: self.client_secret.expose(),
            redirect_uri: &self.redirect_uri,
        })
        .map_err(|_| OkxOAuthError::ExchangeFailed {
            reason: "oauth_exchange_serialize_failed".to_owned(),
        })?;
        let tokens = match post_oauth_token_request(
            &self.http,
            &self.origin,
            &self.token_path,
            body,
            now,
            deadline,
        )
        .await
        {
            TokenHttpResult::Parsed(pair) => pair,
            TokenHttpResult::Revoked { reason } | TokenHttpResult::Ambiguous { reason } => {
                return Err(OkxOAuthError::ExchangeFailed { reason });
            }
        };
        store
            .save_initial_connection(
                connection_id,
                &binding.user_id,
                binding.environment,
                tokens,
                now,
            )
            .await
            .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })
    }

    /// Returns an active access token, rotating at most once via single-refresher generation lease.
    pub async fn ensure_valid_access_token<S, C>(
        &self,
        connection_id: &str,
        store: &S,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OAuthAccessDecision, OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        let record = load_or_not_found(store, connection_id).await?;
        if record.environment == Mode::Live {
            return Err(OkxOAuthError::OrdersBlocked {
                state: record.state,
                reason: "live_mode_forbidden".to_owned(),
            });
        }
        if !matches!(
            record.state,
            OAuthConnectionState::Active | OAuthConnectionState::RefreshInProgress
        ) {
            check_active_state(&record.state)?;
        }
        let now_secs = now.utc().unix_timestamp();
        if now_secs >= record.tokens.refresh_expires_at_unix_secs {
            return Err(expire_refresh(store, connection_id, record.generation, now, false).await);
        }
        if matches!(record.state, OAuthConnectionState::RefreshInProgress) {
            return Ok(OAuthAccessDecision::RefreshInProgress {
                generation: record.generation,
            });
        }
        let refresh_window_start = record
            .tokens
            .access_expires_at_unix_secs
            .saturating_sub(self.refresh_lead_secs);
        if now_secs < refresh_window_start {
            return Ok(OAuthAccessDecision::UseExisting {
                credentials: clone_oauth_credentials(&record.tokens.access_token),
                generation: record.generation,
            });
        }
        let endpoint = RotationEndpoint {
            http: &self.http,
            origin: &self.origin,
            token_path: &self.token_path,
            client_id: &self.client_id,
            client_secret: &self.client_secret,
        };
        rotate_with_lease(&endpoint, connection_id, &record, store, now, deadline).await
    }

    /// Explicitly revokes an OAuth connection, transitioning it to `ReconsentRequired`.
    pub async fn revoke_connection<S, C>(
        &self,
        connection_id: &str,
        reason: &str,
        store: &S,
        clock: &C,
    ) -> Result<(), OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        let record = load_or_not_found(store, connection_id).await?;
        let clean_reason = if is_clean_text(reason) {
            reason
        } else {
            "oauth_revoked"
        };
        store
            .mark_reconsent_required(connection_id, None, record.generation, clean_reason, now)
            .await
            .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })
    }

    /// Order-gate check: permits Bearer credentials only when `Active` and within 1h/3d bounds.
    pub async fn authorize_order_credentials<S, C>(
        &self,
        connection_id: &str,
        store: &S,
        clock: &C,
    ) -> Result<OkxOAuthCredentials, OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        let record = load_active_non_live(store, connection_id).await?;
        verify_active_token_bounds(connection_id, &record, store, now).await
    }

    /// Scoped order-gate check enforcing `Active` state, `record.environment == expected_mode`,
    /// strict `record.account_ref == Some(expected_account_ref)` binding, and 1h/3d token bounds.
    pub async fn authorize_order_credentials_for_scope<S, C>(
        &self,
        connection_id: &str,
        expected_account_ref: &str,
        expected_mode: Mode,
        store: &S,
        clock: &C,
    ) -> Result<OkxOAuthCredentials, OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        let record = load_active_non_live(store, connection_id).await?;
        if expected_mode == Mode::Live || record.environment != expected_mode {
            return Err(OkxOAuthError::OrdersBlocked {
                state: record.state,
                reason: "oauth_mode_mismatch".to_owned(),
            });
        }
        match record.account_ref.as_deref() {
            Some(bound) if !bound.is_empty() && bound == expected_account_ref => {}
            Some(_) => {
                return Err(OkxOAuthError::OrdersBlocked {
                    state: record.state,
                    reason: "oauth_account_mismatch".to_owned(),
                });
            }
            None => {
                return Err(OkxOAuthError::OrdersBlocked {
                    state: record.state,
                    reason: "oauth_account_unbound".to_owned(),
                });
            }
        }
        verify_active_token_bounds(connection_id, &record, store, now).await
    }

    /// Aggregates non-identifying health counters and worker heartbeat staleness.
    pub async fn collect_health_summary<S, C>(
        &self,
        store: &S,
        clock: &C,
    ) -> Result<OAuthHealthSummary, OkxOAuthError>
    where
        S: OkxOAuthStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| OkxOAuthError::ClockFailure)?;
        let now_secs = now.utc().unix_timestamp();
        let rows = store
            .list_connection_meta()
            .await
            .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })?;
        let heartbeat = store
            .last_worker_heartbeat()
            .await
            .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })?;
        Ok(aggregate_health(
            &rows,
            heartbeat,
            now_secs,
            self.refresh_lead_secs,
            self.worker_heartbeat_max_age_secs,
        ))
    }
}

async fn verify_active_token_bounds<S: OkxOAuthStorePort + ?Sized>(
    connection_id: &str,
    record: &OAuthConnectionRecord,
    store: &S,
    now: UtcInstant,
) -> Result<OkxOAuthCredentials, OkxOAuthError> {
    let now_secs = now.utc().unix_timestamp();
    if now_secs >= record.tokens.refresh_expires_at_unix_secs {
        return Err(expire_refresh(store, connection_id, record.generation, now, true).await);
    }
    if now_secs >= record.tokens.access_expires_at_unix_secs {
        return Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::Active,
            reason: "access_token_expired_refresh_required".to_owned(),
        });
    }
    Ok(clone_oauth_credentials(&record.tokens.access_token))
}
