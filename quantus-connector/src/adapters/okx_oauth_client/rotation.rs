//! Single-refresher leased rotation and commit/lock helpers for [`OkxOAuthManager`].
use qb_http_client::NoRetry;
use qb_types::{
    time::{Deadline, UtcInstant},
    Secret,
};

use crate::adapters::{
    okx_oauth::{
        LeaseDecision, OAuthAccessDecision, OAuthConnectionRecord, OAuthTokenPair, OkxOAuthError,
        OkxOAuthStorePort,
    },
    okx_oauth_wire::{
        check_active_state, clone_oauth_credentials, post_oauth_token_request, state_block_reason,
        RefreshTokenBody, TokenHttpResult,
    },
};

pub(super) struct RotationEndpoint<'a> {
    pub(super) http: &'a NoRetry,
    pub(super) origin: &'a str,
    pub(super) token_path: &'a str,
    pub(super) client_id: &'a str,
    pub(super) client_secret: &'a Secret<String>,
}

struct LeasedRotation<'a> {
    connection_id: &'a str,
    refresh_token: &'a str,
    lease_id: u64,
    expected_generation: u64,
    now: UtcInstant,
    deadline: Deadline,
}

pub(super) async fn rotate_with_lease<S: OkxOAuthStorePort + ?Sized>(
    endpoint: &RotationEndpoint<'_>,
    connection_id: &str,
    record: &OAuthConnectionRecord,
    store: &S,
    now: UtcInstant,
    deadline: Deadline,
) -> Result<OAuthAccessDecision, OkxOAuthError> {
    let (lease_id, expected_generation) = match store
        .acquire_refresh_lease(connection_id, record.generation, now)
        .await
        .map_err(|err| OkxOAuthError::StoreUnavailable { reason: err.reason })?
    {
        LeaseDecision::Acquired {
            lease_id,
            generation,
        } => (lease_id, generation),
        LeaseDecision::AlreadyInProgress => {
            return Ok(OAuthAccessDecision::RefreshInProgress {
                generation: record.generation,
            });
        }
        LeaseDecision::GenerationAdvanced(updated) => {
            check_active_state(&updated.state)?;
            return Ok(OAuthAccessDecision::UseExisting {
                credentials: clone_oauth_credentials(&updated.tokens.access_token),
                generation: updated.generation,
            });
        }
        LeaseDecision::StateBlocked(state) => {
            let reason = state_block_reason(&state);
            return Err(OkxOAuthError::OrdersBlocked { state, reason });
        }
        LeaseDecision::NotFound => return Err(OkxOAuthError::ConnectionNotFound),
    };
    let ctx = LeasedRotation {
        connection_id,
        refresh_token: record.tokens.refresh_token.expose(),
        lease_id,
        expected_generation,
        now,
        deadline,
    };
    execute_leased_rotation(endpoint, &ctx, store).await
}

async fn execute_leased_rotation<S: OkxOAuthStorePort + ?Sized>(
    endpoint: &RotationEndpoint<'_>,
    ctx: &LeasedRotation<'_>,
    store: &S,
) -> Result<OAuthAccessDecision, OkxOAuthError> {
    let body = serde_json::to_vec(&RefreshTokenBody {
        grant_type: "refresh_token",
        refresh_token: ctx.refresh_token,
        client_id: endpoint.client_id,
        client_secret: endpoint.client_secret.expose(),
    })
    .map_err(|_| OkxOAuthError::RotationUnknown {
        reason: "oauth_refresh_serialize_failed".to_owned(),
    })?;
    match post_oauth_token_request(
        endpoint.http,
        endpoint.origin,
        endpoint.token_path,
        body,
        ctx.now,
        ctx.deadline,
    )
    .await
    {
        TokenHttpResult::Parsed(new_pair) => commit_or_lock_unknown(ctx, new_pair, store).await,
        TokenHttpResult::Revoked { reason } => {
            if let Err(mark_err) = store
                .mark_reconsent_required(
                    ctx.connection_id,
                    Some(ctx.lease_id),
                    ctx.expected_generation,
                    &reason,
                    ctx.now,
                )
                .await
            {
                return Err(OkxOAuthError::StoreUnavailable {
                    reason: format!("{reason};lock_persist_failed:{}", mark_err.reason),
                });
            }
            Err(OkxOAuthError::ReconsentRequired { reason })
        }
        TokenHttpResult::Ambiguous { reason } => {
            if let Err(mark_err) = store
                .mark_rotation_unknown(
                    ctx.connection_id,
                    ctx.lease_id,
                    ctx.expected_generation,
                    &reason,
                    ctx.now,
                )
                .await
            {
                return Err(OkxOAuthError::StoreUnavailable {
                    reason: format!("{reason};lock_persist_failed:{}", mark_err.reason),
                });
            }
            Err(OkxOAuthError::RotationUnknown { reason })
        }
    }
}

async fn commit_or_lock_unknown<S: OkxOAuthStorePort + ?Sized>(
    ctx: &LeasedRotation<'_>,
    new_pair: OAuthTokenPair,
    store: &S,
) -> Result<OAuthAccessDecision, OkxOAuthError> {
    match store
        .commit_rotated_pair(
            ctx.connection_id,
            ctx.lease_id,
            ctx.expected_generation,
            new_pair,
            ctx.now,
        )
        .await
    {
        Ok(saved) => Ok(OAuthAccessDecision::Rotated {
            credentials: clone_oauth_credentials(&saved.tokens.access_token),
            generation: saved.generation,
        }),
        Err(err) => {
            let reason = format!("oauth_store_commit_failed:{}", err.reason);
            if let Err(mark_err) = store
                .mark_rotation_unknown(
                    ctx.connection_id,
                    ctx.lease_id,
                    ctx.expected_generation,
                    &reason,
                    ctx.now,
                )
                .await
            {
                return Err(OkxOAuthError::StoreUnavailable {
                    reason: format!("{reason};lock_persist_failed:{}", mark_err.reason),
                });
            }
            Err(OkxOAuthError::RotationUnknown { reason })
        }
    }
}
