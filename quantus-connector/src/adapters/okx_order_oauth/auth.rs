//! Live OAuth credential authorization and error mapping for [`super::OkxOAuthOrderGate`].
use qb_types::time::Clock;

use crate::{
    adapters::{
        okx::OkxSpotTdMode,
        okx_auth::{validate_auth_profile, OkxAuthProfile},
        okx_oauth::{OAuthConnectionState, OkxOAuthError, OkxOAuthStorePort},
        okx_order::{OkxNewOrderRequest, OkxOrderError, OkxPreparedOrderWire},
        okx_order_http::{build_verified_batch_wire, build_verified_single_wire},
        okx_order_oauth::OkxOAuthOrderBinding,
    },
    core::Scope,
};

pub(super) fn build_verified_order_wire(
    requests: &[OkxNewOrderRequest],
    batch_cl_ord_ids: Option<&[String]>,
    client_order_id: &str,
    spot_td_mode: Option<OkxSpotTdMode>,
    broker_code: &str,
) -> Result<OkxPreparedOrderWire, OkxOrderError> {
    match (batch_cl_ord_ids, requests) {
        (None, [single]) => {
            build_verified_single_wire(single, spot_td_mode, broker_code, Some(client_order_id))
        }
        (Some(ids), _) => build_verified_batch_wire(requests, spot_td_mode, broker_code, Some(ids)),
        (None, _) => Err(OkxOrderError::pre_send_rejected(
            "okx_empty_order_request_list",
        )),
    }
}

pub(super) async fn authorize_live_oauth_profile<S, C>(
    binding: &OkxOAuthOrderBinding<'_, S>,
    scope: &Scope,
    clock: &C,
) -> Result<OkxAuthProfile, OkxOrderError>
where
    S: OkxOAuthStorePort + ?Sized,
    C: Clock + ?Sized,
{
    let credentials = binding
        .manager
        .authorize_order_credentials_for_scope(
            binding.connection_id,
            &scope.account_ref,
            scope.mode,
            binding.store,
            clock,
        )
        .await
        .map_err(map_oauth_error)?;
    let profile = OkxAuthProfile::OAuth(credentials);
    validate_auth_profile(&profile)
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_oauth_blocked:invalid_access_token"))?;
    Ok(profile)
}

fn map_oauth_error(err: OkxOAuthError) -> OkxOrderError {
    match err {
        OkxOAuthError::ClockFailure => OkxOrderError::ClockFailure,
        OkxOAuthError::OrdersBlocked { state, reason } => {
            let tag = oauth_state_tag(&state);
            OkxOrderError::pre_send_rejected(format!("okx_oauth_blocked:{tag}:{reason}"))
        }
        OkxOAuthError::RotationUnknown { reason } => {
            OkxOrderError::pre_send_rejected(format!("okx_oauth_blocked:rotation_unknown:{reason}"))
        }
        OkxOAuthError::ReconsentRequired { reason } => OkxOrderError::pre_send_rejected(format!(
            "okx_oauth_blocked:reconsent_required:{reason}"
        )),
        OkxOAuthError::ConnectionNotFound => {
            OkxOrderError::pre_send_rejected("okx_oauth_blocked:connection_not_found")
        }
        OkxOAuthError::StoreUnavailable { reason } => OkxOrderError::pre_send_rejected(format!(
            "okx_oauth_blocked:store_unavailable:{reason}"
        )),
        OkxOAuthError::InvalidConfig { reason }
        | OkxOAuthError::StateRejected { reason }
        | OkxOAuthError::ExchangeFailed { reason } => {
            OkxOrderError::pre_send_rejected(format!("okx_oauth_blocked:{reason}"))
        }
    }
}

fn oauth_state_tag(state: &OAuthConnectionState) -> &'static str {
    match state {
        OAuthConnectionState::Active => "active",
        OAuthConnectionState::RefreshInProgress => "refresh_in_progress",
        OAuthConnectionState::RotationUnknown { .. } => "rotation_unknown",
        OAuthConnectionState::ReconsentRequired { .. } => "reconsent_required",
        OAuthConnectionState::Disconnected { .. } => "disconnected",
    }
}
